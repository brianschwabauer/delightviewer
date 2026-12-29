//! `org.mpris.MediaPlayer2` — the desktop's media player interface, so that
//! `playerctl`, a Waybar media module and the hardware media keys act on
//! whatever clip the viewer has open.
//!
//! This is the *service* side of `dbus.rs`: same connection, same wire format,
//! messages going the other way. Nothing outside this file knows it exists
//! beyond four calls in `app.rs` — start it, poll it, publish to it, and the
//! commands it asks for.
//!
//! ## Two threads, one connection, no polling
//!
//! A service has to be able to *receive* a call and *send* a signal, and there
//! is no way to wait on a socket and a channel at once without `select` — i.e.
//! without `libc`. The shape that avoids it: **a reader thread that never
//! writes and a writer thread that never reads.** The reader blocks in `read`
//! forever and forwards whole messages; the writer blocks on one channel that
//! both the reader and the app thread feed, and it is the only thing that ever
//! touches the socket's write end (`dbus::Server` says why that is safe).
//!
//! Both threads are therefore genuinely asleep between events — no timeout
//! loop, nothing woken on a timer — which is the same standard the rest of the
//! viewer holds itself to.
//!
//! ## What is deliberately not here
//!
//! `CanSeek` is `false` and there is no `Seek`, `SetPosition` or `Seeked`: the
//! media keys do not need them, and a seekable MPRIS player owes its
//! subscribers a position signal for every scrub, every frame step and every
//! shuttle rung. `Position` is still answered — the spec makes it mandatory,
//! and it is excluded from `PropertiesChanged` exactly as the spec requires.
//!
//! Every failure here — no session bus, the name already taken, the bus going
//! away mid-session — means *no MPRIS* and nothing else. It is an optional
//! integration in the sense the README's list means: pdfium, `wl-copy`, `gio`.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};

use crate::dbus::{self, Bus, Message, Server, Val};
use crate::state::Waker;

const BUS_NAME: &str = "org.mpris.MediaPlayer2.delightviewer";
const OBJECT: &str = "/org/mpris/MediaPlayer2";
const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPS: &str = "org.freedesktop.DBus.Properties";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

/// The `mpris:trackid` of nothing at all — the spec's own literal, which is
/// what a client checks for rather than an empty metadata dictionary.
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

/// What the bus asked the viewer to do. Each is the transport key it stands in
/// for; `app.rs` turns them into [`crate::command::Command`]s so that a media
/// key and the keyboard go through exactly one router.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    Quit,
}

/// Everything the bus can be told about the transport, as one value.
///
/// The default is "nothing temporal is open", which is what a photograph, a
/// PDF or a blank window publishes: `PlaybackStatus` goes to `Stopped`,
/// `CanPlay`/`CanPause` go to false and the metadata empties. See [`Mpris`] for
/// why that is the whole answer and the bus name is never released.
#[derive(Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Is a video or audio file the thing on screen?
    temporal: bool,
    playing: bool,
    title: String,
    url: String,
    /// A path derived from the file's own path, so navigating away and back
    /// reports the same track rather than a new one.
    track: String,
    /// 0 when the duration is not known yet — an in-progress open, a stream.
    length_us: i64,
    position_us: i64,
    volume: f64,
    /// Is there a file either side of this one in the folder? **Not** a
    /// question about media: `Next` is the right-arrow key, and it works on a
    /// photograph. Reporting otherwise is what turns one arrow key onto a PDF
    /// into a session with no media keys left — `playerctl` refuses a `Next` it
    /// has been told cannot happen.
    has_prev: bool,
    has_next: bool,
}

impl Snapshot {
    /// The state of a clip the player has open.
    pub fn of(path: &Path, playing: bool, position_us: i64, duration_us: i64, volume: f64) -> Self {
        // Every session-bus client reads these, so a stream's URL is published
        // without its userinfo, and the title and track id are made from that
        // same cleaned URL.
        let stream = dv_media::is_stream_url(path);
        let shown = match stream {
            true => PathBuf::from(dlv_doc::without_userinfo(&path.to_string_lossy()).as_ref()),
            false => path.to_path_buf(),
        };
        Snapshot {
            temporal: true,
            playing,
            title: shown
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            url: match stream {
                true => shown.to_string_lossy().into_owned(),
                false => dbus::file_uri(path),
            },
            track: track_id(&shown),
            length_us: duration_us.max(0),
            position_us: position_us.max(0),
            volume,
            ..Snapshot::default()
        }
    }

    /// What the folder either side looks like, which is a separate question
    /// from what is on screen.
    pub fn with_neighbors(mut self, prev: bool, next: bool) -> Self {
        self.has_prev = prev;
        self.has_next = next;
        self
    }
}

/// `/org/mpris/MediaPlayer2/track/<hash>` — a valid object path, stable for a
/// given file, and distinct for different ones. FNV-1a because the requirement
/// is "different files differ", not "an attacker cannot collide them".
fn track_id(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.as_os_str().as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    format!("/org/mpris/MediaPlayer2/track/{hash:016x}")
}

/// One unit of work for the writer thread.
enum Job {
    /// A call the reader took off the wire, to be answered.
    Incoming(Message),
    /// The transport changed. Diffed against what was last announced.
    State(Snapshot),
}

/// The app's end of the service: a channel to the writer thread, the actions
/// coming back, and the last thing published so an unchanged frame is free.
pub struct Mpris {
    jobs: Sender<Job>,
    actions: Receiver<Action>,
    last: Snapshot,
}

impl Mpris {
    /// Start the service. Returns immediately — the connection, the SASL
    /// handshake and `RequestName` all happen on the thread, because all three
    /// block and none of them may be on the event loop.
    ///
    /// A handle is returned even when there will never be a service: the
    /// channels simply have nobody at the far end, `publish` drops what it
    /// sends and `poll` is always empty. That is what makes every caller in
    /// `app.rs` unconditional.
    pub fn start(waker: Arc<OnceLock<Waker>>) -> Mpris {
        let (jobs, work) = mpsc::channel();
        let (act_tx, actions) = mpsc::channel();
        let from_reader = jobs.clone();
        std::thread::spawn(move || match serve(work, from_reader, act_tx, waker) {
            Ok(()) => log::debug!("mpris: service closed"),
            Err(e) => log::info!("mpris: no media-key integration ({e})"),
        });
        Mpris {
            jobs,
            actions,
            last: Snapshot::default(),
        }
    }

    /// Hand the writer thread the current transport state, if it is news.
    ///
    /// Called every frame and cheap to call: the comparison is the whole gate,
    /// and the UI thread's part in the exchange is one `Sender::send`.
    pub fn publish(&mut self, state: Snapshot) {
        if state == self.last {
            return;
        }
        self.last = state.clone();
        let _ = self.jobs.send(Job::State(state));
    }

    /// Everything the bus has asked for since the last look.
    pub fn poll(&mut self) -> Vec<Action> {
        self.actions.try_iter().collect()
    }
}

/// The writer thread: connect, claim the name, hand the reading half to a
/// thread of its own, then answer calls and announce changes until the bus or
/// the process goes away.
fn serve(
    work: Receiver<Job>,
    from_reader: Sender<Job>,
    actions: Sender<Action>,
    waker: Arc<OnceLock<Waker>>,
) -> Result<(), String> {
    let mut bus = Bus::connect()?;
    // A service reads until the bus goes away. The read timeout `connect` sets
    // is for a human at a file chooser, and here it would kill the reader
    // fifteen minutes into a session nobody touched.
    bus.sock.set_read_timeout(None).ok();
    let name = claim_name(&mut bus)?;
    let write_half = bus
        .sock
        .try_clone()
        .map_err(|e| format!("splitting the bus connection: {e}"))?;
    log::info!("t+{:>6.1}ms  mpris-ready  {name}", crate::since_start_ms());

    std::thread::spawn(move || {
        // A read error is the connection ending, which is the only way out:
        // `read_message` steps over a whole message it cannot interpret.
        while let Ok(msg) = bus.read_message() {
            if !msg.is_call() {
                continue;
            }
            if from_reader.send(Job::Incoming(msg)).is_err() {
                break;
            }
        }
        log::debug!("mpris: reader done");
    });

    let mut server = Server::new(write_half);
    let mut state = Snapshot::default();
    for job in work {
        match job {
            Job::Incoming(msg) => answer(&mut server, &msg, &state, &actions, &waker)?,
            Job::State(next) => {
                announce(&mut server, &state, &next)?;
                state = next;
            }
        }
    }
    Ok(())
}

/// Take the well-known name, or the per-instance one the spec provides for a
/// second player. A viewer that finds the name taken and gives up would be a
/// second window with no media keys at all.
fn claim_name(bus: &mut Bus) -> Result<String, String> {
    if bus.request_name(BUS_NAME)? {
        return Ok(BUS_NAME.to_string());
    }
    let name = format!("{BUS_NAME}.instance{}", std::process::id());
    if bus.request_name(&name)? {
        return Ok(name);
    }
    Err("the bus name is taken".into())
}

/// Answer one method call.
///
/// Everything is answered, including the things this service does not do:
/// a caller that gets nothing back waits for its own timeout instead, and a
/// media key that takes 25 seconds to be ignored is worse than one that is
/// refused at once.
fn answer(
    server: &mut Server,
    msg: &Message,
    state: &Snapshot,
    actions: &Sender<Action>,
    waker: &Arc<OnceLock<Waker>>,
) -> Result<(), String> {
    // One object, and only one: a call somewhere else is not ours to answer.
    if msg.path.as_deref() != Some(OBJECT) {
        return server.error(
            msg,
            "org.freedesktop.DBus.Error.UnknownObject",
            "delightviewer has one media player object",
        );
    }
    let act = |a: Action| {
        let _ = actions.send(a);
        // The same doorbell the decode workers ring: the event loop is asleep
        // between frames and a media key has to be able to wake it.
        if let Some(w) = waker.get() {
            w();
        }
    };
    match msg.call() {
        (INTROSPECTABLE, "Introspect") => {
            let mut body = Vec::new();
            Val::Str(INTROSPECTION.to_string()).marshal(&mut body);
            server.reply(msg, Some("s"), &body)
        }
        (PROPS, "Get") => {
            let mut r = dbus::Reader::new(&msg.body);
            // A body that does not read is the caller's mistake, answered as
            // one; returning the error would end the service.
            let (Ok(iface), Ok(prop)) = (r.string(), r.string()) else {
                return invalid_args(server, msg);
            };
            match property(&iface, &prop, state) {
                Some(value) => {
                    let mut body = Vec::new();
                    value.marshal_variant(&mut body);
                    server.reply(msg, Some("v"), &body)
                }
                None => server.error(
                    msg,
                    "org.freedesktop.DBus.Error.UnknownProperty",
                    &format!("no {iface}.{prop}"),
                ),
            }
        }
        (PROPS, "GetAll") => {
            let Ok(iface) = dbus::Reader::new(&msg.body).string() else {
                return invalid_args(server, msg);
            };
            // An unknown interface gets an empty dictionary rather than an
            // error, which is what the spec asks for and what clients that
            // probe every interface they know expect.
            let mut body = Vec::new();
            Val::Dict(properties(&iface, state)).marshal(&mut body);
            server.reply(msg, Some("a{sv}"), &body)
        }
        // Nothing here is writable. `Rate` and `Volume` are the two a client
        // might try; both are the viewer's own business (`↑`/`↓` and the
        // shuttle ladder), and neither has a meaning that survives being set
        // from outside.
        (PROPS, "Set") => server.error(
            msg,
            "org.freedesktop.DBus.Error.PropertyReadOnly",
            "delightviewer's properties are read-only",
        ),

        (ROOT, "Quit") => {
            act(Action::Quit);
            server.reply(msg, None, &[])
        }
        // `CanRaise` is false — a quick-look window is where the compositor put
        // it — so this is a no-op that still has to answer.
        (ROOT, "Raise") => server.reply(msg, None, &[]),

        (PLAYER, "PlayPause") => {
            act(Action::PlayPause);
            server.reply(msg, None, &[])
        }
        (PLAYER, "Play") => {
            act(Action::Play);
            server.reply(msg, None, &[])
        }
        (PLAYER, "Pause") => {
            act(Action::Pause);
            server.reply(msg, None, &[])
        }
        (PLAYER, "Stop") => {
            act(Action::Stop);
            server.reply(msg, None, &[])
        }
        (PLAYER, "Next") => {
            act(Action::Next);
            server.reply(msg, None, &[])
        }
        (PLAYER, "Previous") => {
            act(Action::Previous);
            server.reply(msg, None, &[])
        }
        (_, member) => server.error(
            msg,
            "org.freedesktop.DBus.Error.UnknownMethod",
            &format!("delightviewer does not implement {member}"),
        ),
    }
}

/// The answer to a call whose arguments do not read.
fn invalid_args(server: &mut Server, msg: &Message) -> Result<(), String> {
    server.error(
        msg,
        "org.freedesktop.DBus.Error.InvalidArgs",
        "the arguments do not read as this method's",
    )
}

/// Tell the bus what changed. The comparison is per-property against the
/// values last announced, so a paused clip whose position is ticking emits
/// nothing at all — `Position` is excluded by the spec, and everything else
/// still reads the same.
fn announce(server: &mut Server, old: &Snapshot, new: &Snapshot) -> Result<(), String> {
    let before = properties(PLAYER, old);
    let after = properties(PLAYER, new);
    let changed: Vec<(String, Val)> = after
        .iter()
        .zip(&before)
        .filter(|(a, b)| a != b && a.0 != "Position")
        .map(|(a, _)| a.clone())
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let mut body = Vec::new();
    Val::Str(PLAYER.to_string()).marshal(&mut body);
    Val::Dict(changed).marshal(&mut body);
    // Nothing is ever *invalidated*: every property this service has can be
    // read at any time, so there is never a name to hand back unanswered.
    Val::Strs(Vec::new()).marshal(&mut body);
    server.signal(OBJECT, PROPS, "PropertiesChanged", Some("sa{sv}as"), &body)
}

/// One property, by name.
fn property(iface: &str, name: &str, state: &Snapshot) -> Option<Val> {
    properties(iface, state)
        .into_iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

/// Every property of `iface`, in a fixed order — which is what lets
/// [`announce`] diff two of these lists pairwise.
fn properties(iface: &str, state: &Snapshot) -> Vec<(String, Val)> {
    let pair = |name: &str, value: Val| (name.to_string(), value);
    match iface {
        ROOT => vec![
            pair("CanQuit", Val::Bool(true)),
            // A Wayland quick-look window has no business raising itself, and
            // there is no protocol to do it with that does not go through the
            // compositor's own activation.
            pair("CanRaise", Val::Bool(false)),
            pair("HasTrackList", Val::Bool(false)),
            pair("Identity", Val::Str("Delight Viewer".into())),
            pair("DesktopEntry", Val::Str("delightviewer".into())),
            pair("SupportedUriSchemes", Val::Strs(vec!["file".into()])),
            // Not enumerated: the viewer opens what it can decode, which is
            // whatever ffmpeg was built with, and a list that is wrong is
            // worse than no list.
            pair("SupportedMimeTypes", Val::Strs(Vec::new())),
        ],
        PLAYER => {
            let plays = Val::Bool(state.temporal);
            vec![
                pair(
                    "PlaybackStatus",
                    Val::Str(
                        match (state.temporal, state.playing) {
                            (false, _) => "Stopped",
                            (true, true) => "Playing",
                            (true, false) => "Paused",
                        }
                        .into(),
                    ),
                ),
                pair("Metadata", metadata(state)),
                // The shuttle ladder is the viewer's own control and it is not
                // a *playback rate* anybody outside should read as one, so the
                // reported rate is the only one a client may assume: 1×.
                pair("Rate", Val::F64(1.0)),
                pair("MinimumRate", Val::F64(1.0)),
                pair("MaximumRate", Val::F64(1.0)),
                pair("Volume", Val::F64(state.volume)),
                pair("Position", Val::I64(state.position_us)),
                pair("CanPlay", plays.clone()),
                pair("CanPause", plays),
                pair("CanGoNext", Val::Bool(state.has_next)),
                pair("CanGoPrevious", Val::Bool(state.has_prev)),
                // True whatever is on screen: `Quit` always works, and so do
                // the arrow keys `Next`/`Previous` stand for. A client that is
                // told false ignores the whole interface, which would mean one
                // photograph in a folder of clips silencing the media keys.
                pair("CanControl", Val::Bool(true)),
                pair("CanSeek", Val::Bool(false)),
            ]
        }
        _ => Vec::new(),
    }
}

/// `Metadata` — the one property a Waybar module actually renders.
fn metadata(state: &Snapshot) -> Val {
    if !state.temporal {
        return Val::Dict(vec![("mpris:trackid".into(), Val::Path(NO_TRACK.into()))]);
    }
    let mut entries = vec![
        ("mpris:trackid".to_string(), Val::Path(state.track.clone())),
        ("xesam:title".to_string(), Val::Str(state.title.clone())),
        ("xesam:url".to_string(), Val::Str(state.url.clone())),
    ];
    // Omitted rather than zero while the open is still in flight: a client
    // that is told a clip is 0 µs long draws a full progress bar.
    if state.length_us > 0 {
        entries.push(("mpris:length".to_string(), Val::I64(state.length_us)));
    }
    Val::Dict(entries)
}

/// The static answer to `Introspect`. Static because it is: the object has the
/// same three interfaces for the whole life of the process, and what changes
/// is the *values*, which is what `PropertiesChanged` is for.
const INTROSPECTION: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"><arg name="xml_data" type="s" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="property_name" type="s" direction="in"/>
      <arg name="value" type="v" direction="out"/>
    </method>
    <method name="GetAll">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="properties" type="a{sv}" direction="out"/>
    </method>
    <method name="Set">
      <arg name="interface_name" type="s" direction="in"/>
      <arg name="property_name" type="s" direction="in"/>
      <arg name="value" type="v" direction="in"/>
    </method>
    <signal name="PropertiesChanged">
      <arg name="interface_name" type="s"/>
      <arg name="changed_properties" type="a{sv}"/>
      <arg name="invalidated_properties" type="as"/>
    </signal>
  </interface>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/>
    <method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Pause"/>
    <method name="PlayPause"/>
    <method name="Stop"/>
    <method name="Play"/>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Rate" type="d" access="read"/>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="Volume" type="d" access="read"/>
    <property name="Position" type="x" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn clip() -> Snapshot {
        Snapshot::of(
            &PathBuf::from("/tmp/k-clip-3s.mp4"),
            true,
            1_500_000,
            3_000_000,
            1.0,
        )
        .with_neighbors(true, true)
    }

    #[test]
    fn a_track_id_is_a_stable_object_path() {
        let a = track_id(Path::new("/tmp/one.mp4"));
        assert_eq!(a, track_id(Path::new("/tmp/one.mp4")));
        assert_ne!(a, track_id(Path::new("/tmp/two.mp4")));
        assert!(a.starts_with("/org/mpris/MediaPlayer2/track/"));
        // Every element after the prefix has to be a legal path element.
        let last = a.rsplit('/').next().expect("an element");
        assert!(last.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }

    /// The lifecycle rule (see [`Snapshot`]): a still keeps the bus name and
    /// reports a stopped player with nothing to play — but the arrow keys still
    /// work, which is what keeps the media keys usable afterwards.
    #[test]
    fn a_non_temporal_file_stops_the_player_but_still_navigates() {
        let still = Snapshot::default().with_neighbors(true, true);
        let get = |name: &str| property(PLAYER, name, &still).expect(name);
        assert!(!properties(PLAYER, &still).is_empty());
        assert_eq!(get("PlaybackStatus"), Val::Str("Stopped".into()));
        assert_eq!(get("CanPlay"), Val::Bool(false));
        assert_eq!(get("CanPause"), Val::Bool(false));
        assert_eq!(get("CanGoNext"), Val::Bool(true));
        assert_eq!(get("CanGoPrevious"), Val::Bool(true));
        assert_eq!(get("CanControl"), Val::Bool(true));
        assert_eq!(
            get("Metadata"),
            Val::Dict(vec![("mpris:trackid".into(), Val::Path(NO_TRACK.into()))])
        );
    }

    /// The only file in its folder: nowhere to go in either direction, whatever
    /// it happens to be.
    #[test]
    fn a_lone_file_cannot_be_navigated_away_from() {
        let alone = clip().with_neighbors(false, false);
        assert_eq!(
            property(PLAYER, "CanGoNext", &alone),
            Some(Val::Bool(false))
        );
        assert_eq!(
            property(PLAYER, "CanGoPrevious", &alone),
            Some(Val::Bool(false))
        );
        // …and it is still perfectly playable.
        assert_eq!(property(PLAYER, "CanPlay", &alone), Some(Val::Bool(true)));
    }

    #[test]
    fn a_clip_reports_its_name_and_length() {
        let state = clip();
        assert_eq!(
            property(PLAYER, "PlaybackStatus", &state),
            Some(Val::Str("Playing".into()))
        );
        assert_eq!(property(PLAYER, "CanPlay", &state), Some(Val::Bool(true)));
        let Some(Val::Dict(meta)) = property(PLAYER, "Metadata", &state) else {
            panic!("no metadata");
        };
        let by = |k: &str| {
            meta.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(by("xesam:title"), Some(Val::Str("k-clip-3s.mp4".into())));
        assert_eq!(by("mpris:length"), Some(Val::I64(3_000_000)));
        assert_eq!(
            by("xesam:url"),
            Some(Val::Str("file:///tmp/k-clip-3s.mp4".into()))
        );
        // A duration that is not known yet is left out entirely.
        let opening = Snapshot::of(Path::new("/tmp/a.mp4"), false, 0, 0, 1.0);
        let Some(Val::Dict(meta)) = property(PLAYER, "Metadata", &opening) else {
            panic!("no metadata");
        };
        assert!(!meta.iter().any(|(k, _)| k == "mpris:length"));
    }

    /// A `Get` or `GetAll` whose body does not read is refused, and the
    /// service goes on; an error here used to end it for the session.
    #[test]
    fn a_call_with_a_body_that_does_not_read_is_refused_not_fatal() {
        use std::io::Read;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("pair");
        theirs
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("timeout");
        let mut server = Server::new(ours);
        let (actions, _rx) = mpsc::channel();
        let waker = Arc::new(OnceLock::new());
        for member in ["Get", "GetAll"] {
            let mut call = Message::default();
            call.path = Some(OBJECT.into());
            call.interface = Some(PROPS.into());
            call.member = Some(member.into());
            call.serial = 9;
            call.body = vec![0xff, 0xff];
            assert_eq!(
                answer(&mut server, &call, &Snapshot::default(), &actions, &waker),
                Ok(())
            );
            let mut buf = [0u8; 512];
            let n = (&theirs).read(&mut buf).expect("a reply");
            let reply = String::from_utf8_lossy(&buf[..n]);
            assert!(reply.contains("InvalidArgs"), "{reply}");
        }
    }

    /// A stream's password never reaches the bus: not in the URL, the title
    /// or the track id. A local file is still a `file://` URI.
    #[test]
    fn a_stream_is_published_without_its_credentials() {
        let secret = Snapshot::of(
            Path::new("rtsp://admin:hunter2@cam.local:554/live"),
            true,
            0,
            0,
            1.0,
        );
        let clean = Snapshot::of(Path::new("rtsp://cam.local:554/live"), true, 0, 0, 1.0);
        assert_eq!(secret.url, "rtsp://cam.local:554/live");
        assert_eq!(secret.title, "live");
        assert_eq!(secret.track, clean.track);
        // With no path, the name is the host, not the userinfo.
        let bare = Snapshot::of(Path::new("rtsp://admin:hunter2@cam.local"), true, 0, 0, 1.0);
        assert_eq!(bare.url, "rtsp://cam.local");
        assert_eq!(bare.title, "cam.local");
        for s in [&secret, &bare] {
            assert!(
                ![&s.url, &s.title, &s.track]
                    .iter()
                    .any(|f| f.contains("hunter2") || f.contains("admin")),
                "{} {} {}",
                s.url,
                s.title,
                s.track
            );
        }
        let file = Snapshot::of(Path::new("/tmp/a b.mp4"), true, 0, 0, 1.0);
        assert_eq!(file.url, "file:///tmp/a%20b.mp4");
    }

    #[test]
    fn the_root_interface_names_the_desktop_entry() {
        let state = Snapshot::default();
        assert_eq!(
            property(ROOT, "Identity", &state),
            Some(Val::Str("Delight Viewer".into()))
        );
        assert_eq!(
            property(ROOT, "DesktopEntry", &state),
            Some(Val::Str("delightviewer".into()))
        );
        assert_eq!(property(ROOT, "CanQuit", &state), Some(Val::Bool(true)));
        assert_eq!(property(ROOT, "CanRaise", &state), Some(Val::Bool(false)));
        assert_eq!(property(ROOT, "PlaybackStatus", &state), None);
        assert!(properties("com.example.Nothing", &state).is_empty());
    }

    /// Both interfaces' property lists have to be diffable pairwise, which is
    /// only true while they are the same length in the same order.
    #[test]
    fn property_lists_line_up_between_snapshots() {
        for iface in [ROOT, PLAYER] {
            let a = properties(iface, &Snapshot::default());
            let b = properties(iface, &clip());
            assert_eq!(a.len(), b.len(), "{iface}");
            for (x, y) in a.iter().zip(&b) {
                assert_eq!(x.0, y.0, "{iface}");
            }
        }
    }

    /// The introspection XML is what `busctl introspect` and every generated
    /// proxy read, so it must at least mention everything that is answered.
    #[test]
    fn introspection_covers_every_property_and_method() {
        for iface in [ROOT, PLAYER, PROPS, INTROSPECTABLE] {
            assert!(
                INTROSPECTION.contains(&format!("name=\"{iface}\"")),
                "{iface}"
            );
        }
        for iface in [ROOT, PLAYER] {
            for (name, _) in properties(iface, &clip()) {
                assert!(
                    INTROSPECTION.contains(&format!("property name=\"{name}\"")),
                    "{name}"
                );
            }
        }
        for member in [
            "Quit",
            "Raise",
            "Play",
            "Pause",
            "PlayPause",
            "Stop",
            "Next",
            "Previous",
        ] {
            assert!(
                INTROSPECTION.contains(&format!("method name=\"{member}\"")),
                "{member}"
            );
        }
    }
}
