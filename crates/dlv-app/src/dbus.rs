//! Just enough D-Bus to ask the desktop for a file.
//!
//! `o` opens the **system's own** file chooser, which on the freedesktop stack
//! means `org.freedesktop.portal.Desktop`'s `FileChooser.OpenFile`. Going
//! through the portal rather than drawing a picker is the whole point: it is
//! the dialog the rest of the desktop uses, it honors whatever the user
//! configured as their chooser — on this machine that is
//! `xdg-desktop-portal-termfilechooser`, i.e. **yazi** — and it needs no
//! toolkit linked into a viewer that has deliberately never had one.
//!
//! ## Why this file exists at all
//!
//! The obvious implementation is to shell out (`gdbus call …`), the way
//! `fileops.rs` shells out to `wl-copy` and `gio`. It cannot work here, and
//! the reason is worth writing down so nobody tries it again: a portal request
//! answers **asynchronously**, on a `Response` signal delivered to the caller's
//! own bus connection, and the portal cancels any request whose caller
//! disconnects. `gdbus call` exits as soon as it has the request handle, which
//! takes the connection with it and cancels the dialog before anyone can pick
//! anything. One connection has to stay open from the call to the answer.
//!
//! The alternative is a D-Bus crate, and `zbus`/`ashpd` is a large tree —
//! async runtime included — for one keystroke. What is actually needed is:
//! connect to a unix socket, do the one-line SASL handshake, marshal a call
//! whose arguments are `(s, s, a{sv})`, and read messages until the `Response`
//! arrives. That is this file. It implements the subset of the wire format
//! those two messages use and nothing else; anything unexpected is an error,
//! not a best guess.
//!
//! Everything here **blocks** — the dialog is open for as long as someone is
//! choosing — so it runs on a thread of its own (`fileops::pick_file`), never
//! on the event loop.
//!
//! ## The other direction
//!
//! `mpris.rs` puts the viewer *on* the bus rather than asking it for something,
//! and it is built out of the same pieces: [`Bus`] connects and claims a name,
//! [`Server`] writes the three kinds of message a service sends (a return, an
//! error, a signal), and [`Val`] marshals the handful of types MPRIS
//! properties are made of. The wire format is one implementation; only the
//! messages differ.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Little-endian, which is what every machine this runs on is.
const LE: u8 = b'l';
/// Big-endian: measured so it can be skipped, and never parsed.
const BE: u8 = b'B';

/// How deep variants and structs may nest inside one another. A value deeper
/// than this is refused rather than followed down the stack.
const MAX_DEPTH: usize = 64;

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

/// A reply we are not going to read. Set on everything a *service* sends —
/// a return, an error, a signal — because nobody replies to those.
const NO_REPLY_EXPECTED: u8 = 1;

// Header field codes (§ message protocol).
const F_PATH: u8 = 1;
const F_INTERFACE: u8 = 2;
const F_MEMBER: u8 = 3;
const F_ERROR_NAME: u8 = 4;
const F_REPLY_SERIAL: u8 = 5;
const F_DESTINATION: u8 = 6;
const F_SENDER: u8 = 7;
const F_SIGNATURE: u8 = 8;

/// `RequestName` flags: do not sit in the queue behind whoever has the name.
/// A viewer waiting to inherit a name would come alive as a media player
/// minutes after the window it belongs to went away.
const NAME_DO_NOT_QUEUE: u32 = 4;
/// `RequestName` replies worth telling apart: we have it, or we already did.
const NAME_PRIMARY_OWNER: u32 = 1;
const NAME_ALREADY_OWNER: u32 = 4;

/// A dialog nobody ever answers must not pin a thread for the life of the
/// process. Generous on purpose: the picker is a human at a file manager.
const DIALOG_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Open the desktop's file chooser and block until it is answered.
///
/// `Ok(None)` is the user canceling, which is not an error and must not be
/// toasted as one. `Err` is the portal being unreachable or answering
/// something this parser does not understand.
pub fn pick_file(title: &str, filter: &[&str]) -> Result<Option<PathBuf>, String> {
    let mut bus = Bus::connect()?;
    let handle = bus.open_file(title, filter)?;
    log::debug!("portal: request {handle}");
    bus.await_response(&handle)
}

/// Show `path` in the desktop's file manager, selected in its own folder.
///
/// `org.freedesktop.FileManager1.ShowItems` is the interface every file
/// manager on this stack implements, and it *selects* the file rather than
/// merely opening the directory — which is the difference between "there it
/// is" and "somewhere in here". Unlike the portal above it is an ordinary
/// method call with an ordinary reply, so it needs none of that machinery
/// beyond the connection: no request object, no signal to wait for.
///
/// `Err` is a desktop with no such service, which is not an error worth
/// putting in front of anybody — the caller falls back to opening the folder
/// (`fileops::reveal`).
pub fn show_in_file_manager(path: &std::path::Path) -> Result<(), String> {
    let mut bus = Bus::connect()?;
    // A method call the bus itself answers, unlike the dialog `connect` sets
    // the timeout for: the only wait here is a file manager being started.
    bus.sock
        .set_read_timeout(Some(Duration::from_secs(20)))
        .ok();
    let mut body = Vec::new();
    marshal_string_array(&mut body, &[file_uri(path)]);
    // The startup id, which we do not have. An empty string is what every
    // caller without one sends.
    marshal_string(&mut body, "");
    let serial = bus.send_call(
        "org.freedesktop.FileManager1",
        "/org/freedesktop/FileManager1",
        "org.freedesktop.FileManager1",
        "ShowItems",
        Some("ass"),
        &body,
    )?;
    loop {
        let msg = bus.read_message()?;
        if msg.reply_serial != Some(serial) {
            continue;
        }
        return match msg.kind {
            MSG_METHOD_RETURN => Ok(()),
            _ => Err(format!("the file manager refused: {}", msg.error_text())),
        };
    }
}

/// `file://` URI for a path, percent-encoding everything that is not an
/// unreserved character. The bytes go through as they are — a path is not
/// text, and re-encoding one through a lossy conversion is how a file with a
/// non-UTF-8 name stops being findable.
pub fn file_uri(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for b in path.as_os_str().as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ── The connection ─────────────────────────────────────────────────────────

pub struct Bus {
    pub sock: UnixStream,
    serial: u32,
    /// Anything read past the end of one message, kept for the next.
    buf: Vec<u8>,
}

impl Bus {
    pub fn connect() -> Result<Bus, String> {
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .map_err(|_| "no DBUS_SESSION_BUS_ADDRESS — is there a session bus?".to_string())?;
        let path = socket_path(&address)?;
        let sock = UnixStream::connect(&path)
            .map_err(|e| format!("connecting to the session bus at {path}: {e}"))?;
        sock.set_read_timeout(Some(DIALOG_TIMEOUT)).ok();
        sock.set_write_timeout(Some(Duration::from_secs(10))).ok();
        let mut bus = Bus {
            sock,
            serial: 0,
            buf: Vec::new(),
        };
        bus.authenticate()?;
        bus.hello()?;
        Ok(bus)
    }

    /// SASL EXTERNAL: the kernel already told the bus who we are, so the whole
    /// handshake is "here is my uid in hex" and a `BEGIN`.
    fn authenticate(&mut self) -> Result<(), String> {
        let uid = unsafe_free_uid();
        let hex: String = uid
            .to_string()
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect();
        // The leading NUL is part of the protocol, not part of the line.
        self.sock
            .write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())
            .map_err(|e| format!("bus auth: {e}"))?;
        let line = self.read_line()?;
        if !line.starts_with("OK") {
            return Err(format!("bus refused EXTERNAL auth: {line}"));
        }
        self.sock
            .write_all(b"BEGIN\r\n")
            .map_err(|e| format!("bus auth: {e}"))?;
        Ok(())
    }

    /// One `\r\n`-terminated line of the pre-`BEGIN` text protocol.
    fn read_line(&mut self) -> Result<String, String> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = self
                .sock
                .read(&mut byte)
                .map_err(|e| format!("bus auth: {e}"))?;
            if n == 0 {
                return Err("bus closed during auth".into());
            }
            line.push(byte[0]);
            if line.ends_with(b"\r\n") {
                line.truncate(line.len() - 2);
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            if line.len() > 4096 {
                return Err("bus auth: reply too long".into());
            }
        }
    }

    /// `org.freedesktop.DBus.Hello` — mandatory first call; the reply is our
    /// unique name, which this client never needs to look at.
    fn hello(&mut self) -> Result<(), String> {
        let serial = self.send_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            None,
            &[],
        )?;
        loop {
            let msg = self.read_message()?;
            match msg.kind {
                MSG_METHOD_RETURN if msg.reply_serial == Some(serial) => return Ok(()),
                MSG_ERROR if msg.reply_serial == Some(serial) => {
                    return Err(format!("Hello failed: {}", msg.error_text()))
                }
                _ => continue,
            }
        }
    }

    /// `org.freedesktop.DBus.RequestName(name, flags)` — `Ok(false)` is somebody
    /// else already having it, which is a second viewer and not an error.
    pub fn request_name(&mut self, name: &str) -> Result<bool, String> {
        let mut body = Vec::new();
        marshal_string(&mut body, name);
        pad_to(&mut body, 4);
        body.extend_from_slice(&NAME_DO_NOT_QUEUE.to_le_bytes());
        let serial = self.send_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            Some("su"),
            &body,
        )?;
        loop {
            let msg = self.read_message()?;
            if msg.reply_serial != Some(serial) {
                continue;
            }
            return match msg.kind {
                MSG_METHOD_RETURN => {
                    let code = Reader::new(&msg.body).u32()?;
                    Ok(code == NAME_PRIMARY_OWNER || code == NAME_ALREADY_OWNER)
                }
                _ => Err(format!("RequestName failed: {}", msg.error_text())),
            };
        }
    }

    /// `FileChooser.OpenFile(parent_window, title, options)` → the request's
    /// object path, which the answer will arrive on.
    fn open_file(&mut self, title: &str, filter: &[&str]) -> Result<String, String> {
        let mut body = Vec::new();
        // parent_window: empty, because a Wayland window handle needs the
        // xdg-foreign protocol and a parentless portal dialog is fine.
        marshal_string(&mut body, "");
        marshal_string(&mut body, title);
        marshal_options(&mut body, filter);
        let serial = self.send_call(
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.FileChooser",
            "OpenFile",
            Some("ssa{sv}"),
            &body,
        )?;
        loop {
            let msg = self.read_message()?;
            match msg.kind {
                MSG_METHOD_RETURN if msg.reply_serial == Some(serial) => {
                    let mut r = Reader::new(&msg.body);
                    // The reply is `(o)` — one object path.
                    return r.object_path();
                }
                MSG_ERROR if msg.reply_serial == Some(serial) => {
                    return Err(format!("the file chooser refused: {}", msg.error_text()))
                }
                _ => continue,
            }
        }
    }

    /// Block until `Request.Response` arrives for `handle`.
    ///
    /// Response codes are the portal's own: 0 chose something, 1 canceled,
    /// 2 ended some other way. Only 0 carries a `uris` array.
    fn await_response(&mut self, handle: &str) -> Result<Option<PathBuf>, String> {
        let deadline = Instant::now() + DIALOG_TIMEOUT;
        loop {
            if Instant::now() > deadline {
                return Err("the file chooser never answered".into());
            }
            let msg = self.read_message()?;
            if msg.kind != MSG_SIGNAL
                || msg.member.as_deref() != Some("Response")
                || msg.path.as_deref() != Some(handle)
            {
                continue;
            }
            let mut r = Reader::new(&msg.body);
            let code = r.u32()?;
            if code != 0 {
                log::debug!("portal: response {code} (canceled)");
                return Ok(None);
            }
            let uris = r.results_uris()?;
            let Some(uri) = uris.first() else {
                return Ok(None);
            };
            return Ok(Some(uri_to_path(uri)?));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: Option<&str>,
        body: &[u8],
    ) -> Result<u32, String> {
        self.serial += 1;
        let serial = self.serial;

        // The header's field array, itself a marshaled `a(yv)`.
        let mut fields = Vec::new();
        push_field(&mut fields, F_PATH, 'o', path);
        push_field(&mut fields, F_DESTINATION, 's', destination);
        push_field(&mut fields, F_INTERFACE, 's', interface);
        push_field(&mut fields, F_MEMBER, 's', member);
        if let Some(sig) = signature {
            push_signature_field(&mut fields, sig);
        }

        // Flags 0: we want the reply.
        let out = encode_message(MSG_METHOD_CALL, 0, serial, &fields, body);
        self.sock
            .write_all(&out)
            .map_err(|e| format!("writing to the bus: {e}"))?;
        Ok(serial)
    }

    /// Read the next message this reader understands off the wire.
    ///
    /// A message that frames correctly but does not parse (big-endian, a type
    /// the reader does not handle, nested too deeply) is dropped whole and
    /// the next one is read: one odd message from some other client must not
    /// end the connection. Only an I/O error or a header whose length cannot
    /// be trusted is an error, because after either the stream is out of step.
    pub fn read_message(&mut self) -> Result<Message, String> {
        loop {
            // The fixed header is 16 bytes; the field array's length is the
            // last 4 of them, which is what makes the rest measurable.
            self.fill(16)?;
            let total = frame_len(&self.buf)?;
            self.fill(total)?;
            let parsed = parse_message(&self.buf[..total]);
            // Anything the socket handed over past this message belongs to the
            // next one.
            self.buf.drain(..total);
            match parsed {
                Ok(msg) => return Ok(msg),
                Err(e) => log::debug!("dbus: skipped a message ({e})"),
            }
        }
    }

    /// Read until `self.buf` holds at least `want` bytes.
    fn fill(&mut self, want: usize) -> Result<(), String> {
        let mut chunk = [0u8; 4096];
        while self.buf.len() < want {
            let n = self
                .sock
                .read(&mut chunk)
                .map_err(|e| format!("reading from the bus: {e}"))?;
            if n == 0 {
                return Err("the session bus closed the connection".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }
}

/// The process uid, without `libc` and without `unsafe`: `/proc/self` is owned
/// by the process that is asking.
fn unsafe_free_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(1000)
}

/// The socket out of a bus address. Only `unix:path=` is handled — an abstract
/// socket would need a raw `sockaddr_un`, i.e. `unsafe`, and no session bus
/// this decade uses one.
fn socket_path(address: &str) -> Result<String, String> {
    for part in address.split(';') {
        for kv in part.trim_start_matches("unix:").split(',') {
            if let Some(path) = kv.strip_prefix("path=") {
                return Ok(path.to_string());
            }
        }
    }
    Err(format!("unsupported bus address: {address}"))
}

/// `file:///a/b%20c` → `/a/b c`.
fn uri_to_path(uri: &str) -> Result<PathBuf, String> {
    let encoded = uri
        .strip_prefix("file://")
        .ok_or_else(|| format!("the chooser returned a non-local file: {uri}"))?;
    let bytes = encoded.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

// ── Messages ───────────────────────────────────────────────────────────────

#[derive(Default)]
pub struct Message {
    pub kind: u8,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    /// Who sent it, as their unique name — which is where a *reply* has to be
    /// addressed, so a service cannot do without it.
    pub sender: Option<String>,
    error_name: Option<String>,
    reply_serial: Option<u32>,
    pub serial: u32,
    pub body: Vec<u8>,
}

impl Message {
    /// Is this something a service has to answer?
    pub fn is_call(&self) -> bool {
        self.kind == MSG_METHOD_CALL
    }

    /// The `(interface, member)` a call names, for dispatch. An interfaceless
    /// call is legal on the wire and means "whichever interface has it", which
    /// this service does not implement — it answers `UnknownMethod`.
    pub fn call(&self) -> (&str, &str) {
        (
            self.interface.as_deref().unwrap_or_default(),
            self.member.as_deref().unwrap_or_default(),
        )
    }

    fn error_text(&self) -> String {
        let name = self.error_name.clone().unwrap_or_default();
        // An error's body starts with a human-readable string, when it has one.
        match Reader::new(&self.body).string() {
            Ok(text) if !text.is_empty() => format!("{name}: {text}"),
            _ => name,
        }
    }
}

/// How many bytes the message starting at `head` occupies, from its first 16.
/// A big-endian message is measured too, so it can be stepped over.
fn frame_len(head: &[u8]) -> Result<usize, String> {
    let read: fn(&[u8], usize) -> Result<u32, String> = match head.first() {
        Some(&LE) => u32_at,
        Some(&BE) => u32_be_at,
        _ => return Err("not a D-Bus message".into()),
    };
    let body_len = read(head, 4)? as usize;
    let fields_len = read(head, 12)? as usize;
    let total = (16 + fields_len).next_multiple_of(8) + body_len;
    if total > 64 * 1024 * 1024 {
        return Err("absurd message length from the bus".into());
    }
    Ok(total)
}

/// One complete message, understood. Split from the framing above so a
/// hand-built message can be checked without a socket.
fn parse_message(bytes: &[u8]) -> Result<Message, String> {
    if bytes.first() == Some(&BE) {
        return Err("big-endian message from the bus (unsupported)".into());
    }
    let total = frame_len(bytes)?;
    if bytes.len() < total {
        return Err("truncated D-Bus message".into());
    }
    let fields_end = 16 + u32_at(bytes, 12)? as usize;
    let mut msg = Message {
        kind: bytes[1],
        serial: u32_at(bytes, 8)?,
        body: bytes[fields_end.next_multiple_of(8)..total].to_vec(),
        ..Message::default()
    };
    parse_header_fields(&bytes[16..fields_end], &mut msg)?;
    Ok(msg)
}

/// The header's `a(yv)`: a field code and a variant, each struct 8-aligned.
fn parse_header_fields(bytes: &[u8], msg: &mut Message) -> Result<(), String> {
    let mut r = Reader::new(bytes);
    while r.pos < bytes.len() {
        r.align(8)?;
        if r.pos >= bytes.len() {
            break;
        }
        let code = r.u8()?;
        let sig = r.signature()?;
        match (code, sig.as_str()) {
            (F_PATH, "o") => msg.path = Some(r.object_path()?),
            (F_INTERFACE, "s") => msg.interface = Some(r.string()?),
            (F_MEMBER, "s") => msg.member = Some(r.string()?),
            (F_SENDER, "s") => msg.sender = Some(r.string()?),
            (F_ERROR_NAME, "s") => msg.error_name = Some(r.string()?),
            (F_REPLY_SERIAL, "u") => msg.reply_serial = Some(r.u32()?),
            // Everything else (destination, signature, unix fds) is read past
            // rather than understood — a field this code does not use must not
            // be able to fail a message it otherwise could parse.
            (_, sig) => r.skip(sig)?,
        }
    }
    Ok(())
}

// ── The writing half of a service ──────────────────────────────────────────

/// The write end of a connection somebody else is reading.
///
/// D-Bus messages are independent, so one thread may sit blocked in `read`
/// while another writes — **provided there is exactly one writer**, which is
/// what this type is for: `mpris.rs` gives the reader thread nothing but the
/// socket and every reply, error and signal goes out through here. Serials are
/// this end's alone for the same reason.
pub struct Server {
    sock: UnixStream,
    serial: u32,
}

impl Server {
    pub fn new(sock: UnixStream) -> Server {
        Server { sock, serial: 0 }
    }

    /// A `METHOD_RETURN` for `to`. `signature` is `None` for the many MPRIS
    /// methods whose answer is nothing at all.
    pub fn reply(
        &mut self,
        to: &Message,
        signature: Option<&str>,
        body: &[u8],
    ) -> Result<(), String> {
        let mut fields = Vec::new();
        push_u32_field(&mut fields, F_REPLY_SERIAL, to.serial);
        if let Some(sender) = &to.sender {
            push_field(&mut fields, F_DESTINATION, 's', sender);
        }
        if let Some(sig) = signature {
            push_signature_field(&mut fields, sig);
        }
        self.write(MSG_METHOD_RETURN, &fields, body)
    }

    /// An `ERROR` for `to` — a property that cannot be set, a method that does
    /// not exist. Saying so is not optional: a caller that gets no answer at
    /// all waits for its timeout instead.
    pub fn error(&mut self, to: &Message, name: &str, text: &str) -> Result<(), String> {
        let mut fields = Vec::new();
        push_u32_field(&mut fields, F_REPLY_SERIAL, to.serial);
        if let Some(sender) = &to.sender {
            push_field(&mut fields, F_DESTINATION, 's', sender);
        }
        push_field(&mut fields, F_ERROR_NAME, 's', name);
        push_signature_field(&mut fields, "s");
        let mut body = Vec::new();
        marshal_string(&mut body, text);
        self.write(MSG_ERROR, &fields, &body)
    }

    /// A broadcast: no destination, and nobody is obliged to be listening.
    pub fn signal(
        &mut self,
        path: &str,
        interface: &str,
        member: &str,
        signature: Option<&str>,
        body: &[u8],
    ) -> Result<(), String> {
        let mut fields = Vec::new();
        push_field(&mut fields, F_PATH, 'o', path);
        push_field(&mut fields, F_INTERFACE, 's', interface);
        push_field(&mut fields, F_MEMBER, 's', member);
        if let Some(sig) = signature {
            push_signature_field(&mut fields, sig);
        }
        self.write(MSG_SIGNAL, &fields, body)
    }

    fn write(&mut self, kind: u8, fields: &[u8], body: &[u8]) -> Result<(), String> {
        self.serial += 1;
        let out = encode_message(kind, NO_REPLY_EXPECTED, self.serial, fields, body);
        self.sock
            .write_all(&out)
            .map_err(|e| format!("writing to the bus: {e}"))
    }
}

// ── Marshaling ────────────────────────────────────────────────────────────

/// The fixed 16-byte header, the field array, and the body on its own 8-byte
/// boundary. Every message this file sends is built here.
fn encode_message(kind: u8, flags: u8, serial: u32, fields: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + body.len());
    out.push(LE);
    out.push(kind);
    out.push(flags);
    out.push(1); // protocol version
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    out.extend_from_slice(fields);
    // The body starts on an 8-byte boundary, whatever the fields left.
    pad_to(&mut out, 8);
    out.extend_from_slice(body);
    out
}

fn pad_to(out: &mut Vec<u8>, align: usize) {
    while !out.len().is_multiple_of(align) {
        out.push(0);
    }
}

fn marshal_string(out: &mut Vec<u8>, s: &str) {
    pad_to(out, 4);
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    out.push(0);
}

/// Any array: the length word, the first element on its own boundary, the
/// contents, and the length back-patched once they are there.
///
/// The length counts the *contents* and nothing else — not itself, and not the
/// padding between it and the first element, which is why it can only be
/// written afterwards. `elem_align` is the element type's own alignment: 8 for
/// a struct or a dict entry, 4 for a string.
///
/// Every offset is measured against `out`'s own start, which is correct
/// wherever a body is built in one buffer: the body itself begins 8-aligned.
fn marshal_array(out: &mut Vec<u8>, elem_align: usize, contents: impl FnOnce(&mut Vec<u8>)) {
    pad_to(out, 4);
    let len_at = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    pad_to(out, elem_align);
    let start = out.len();
    contents(out);
    let len = (out.len() - start) as u32;
    out[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
}

/// `as` — an array of strings, at the top level of a body.
fn marshal_string_array(out: &mut Vec<u8>, items: &[String]) {
    marshal_array(out, 4, |out| {
        for item in items {
            marshal_string(out, item);
        }
    });
}

/// A value of one of the types a D-Bus **property** is made of — which, for
/// MPRIS, is this whole list and nothing else.
///
/// It exists because properties are answered as variants: `Get` returns one,
/// `GetAll` returns a dictionary of them, and `PropertiesChanged` carries the
/// same dictionary again. One type that knows both its signature and how to
/// write itself makes all three a two-liner, and the nesting (`Metadata` is an
/// `a{sv}` inside a variant inside an `a{sv}`) comes out for free.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    /// An object path — `mpris:trackid`'s type, and distinct from a string on
    /// the wire only in its signature.
    Path(String),
    Bool(bool),
    F64(f64),
    I64(i64),
    Strs(Vec<String>),
    Dict(Vec<(String, Val)>),
}

impl Val {
    fn signature(&self) -> &'static str {
        match self {
            Val::Str(_) => "s",
            Val::Path(_) => "o",
            Val::Bool(_) => "b",
            Val::F64(_) => "d",
            Val::I64(_) => "x",
            Val::Strs(_) => "as",
            Val::Dict(_) => "a{sv}",
        }
    }

    /// The value on its own, at whatever offset `out` has reached.
    pub fn marshal(&self, out: &mut Vec<u8>) {
        match self {
            // An object path is marshaled exactly as a string is.
            Val::Str(s) | Val::Path(s) => marshal_string(out, s),
            Val::Bool(v) => {
                pad_to(out, 4);
                out.extend_from_slice(&(*v as u32).to_le_bytes());
            }
            Val::F64(v) => {
                pad_to(out, 8);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Val::I64(v) => {
                pad_to(out, 8);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Val::Strs(items) => marshal_string_array(out, items),
            Val::Dict(entries) => marshal_array(out, 8, |out| {
                for (key, value) in entries {
                    // Each `{sv}` is a struct, so each starts 8-aligned.
                    pad_to(out, 8);
                    marshal_string(out, key);
                    value.marshal_variant(out);
                }
            }),
        }
    }

    /// The value wrapped as a `v`: its signature, then itself.
    pub fn marshal_variant(&self, out: &mut Vec<u8>) {
        marshal_signature(out, self.signature());
        self.marshal(out);
    }
}

fn marshal_signature(out: &mut Vec<u8>, s: &str) {
    out.push(s.len() as u8);
    out.extend_from_slice(s.as_bytes());
    out.push(0);
}

/// `a{sv}` — the call's options.
///
/// `handle_token` is the only one that matters for correctness: it is what
/// makes the request's object path predictable, and the portal wants one.
/// `multiple: false` and the filter are what make it the right *dialog*.
fn marshal_options(out: &mut Vec<u8>, filter: &[&str]) {
    let mut dict = Vec::new();
    // Every offset inside the array is aligned against the **message body**,
    // not against the scratch buffer the entries are built in — so the entries
    // have to know where they are going to land. That is the length word
    // (4-aligned), plus the length itself, plus whatever padding gets the
    // first entry onto its own 8-byte boundary. Getting this four bytes wrong
    // is a message the bus disconnects over rather than complains about.
    let base = {
        pad_to(out, 4);
        (out.len() + 4).next_multiple_of(8)
    };
    let entry =
        |dict: &mut Vec<u8>, base: usize, key: &str, write: &dyn Fn(&mut Vec<u8>, usize)| {
            while !(base + dict.len()).is_multiple_of(8) {
                dict.push(0);
            }
            marshal_string_at(dict, base, key);
            write(dict, base);
        };
    entry(&mut dict, base, "handle_token", &|d, b| {
        marshal_signature(d, "s");
        // Unique per call: two pickers open at once must not share a request.
        marshal_string_at(d, b, &token());
    });
    entry(&mut dict, base, "multiple", &|d, b| {
        marshal_signature(d, "b");
        while !(b + d.len()).is_multiple_of(4) {
            d.push(0);
        }
        d.extend_from_slice(&0u32.to_le_bytes());
    });
    if !filter.is_empty() {
        let globs: Vec<String> = filter.iter().map(|e| format!("*.{e}")).collect();
        entry(&mut dict, base, "filters", &|d, b| {
            marshal_signature(d, "a(sa(us))");
            marshal_filters(d, b, &globs);
        });
    }

    out.extend_from_slice(&(dict.len() as u32).to_le_bytes());
    pad_to(out, 8);
    out.extend_from_slice(&dict);
}

/// A string written into a buffer whose alignment is measured from `base`
/// rather than from the buffer's own start.
fn marshal_string_at(out: &mut Vec<u8>, base: usize, s: &str) {
    while !(base + out.len()).is_multiple_of(4) {
        out.push(0);
    }
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    out.push(0);
}

/// `a(sa(us))` — one filter named "Media", listing every glob.
fn marshal_filters(out: &mut Vec<u8>, base: usize, globs: &[String]) {
    while !(base + out.len()).is_multiple_of(4) {
        out.push(0);
    }
    let len_at = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    while !(base + out.len()).is_multiple_of(8) {
        out.push(0);
    }
    let array_start = out.len();

    // The single `(sa(us))` struct.
    marshal_string_at(out, base, "Media");
    while !(base + out.len()).is_multiple_of(4) {
        out.push(0);
    }
    let inner_len_at = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    while !(base + out.len()).is_multiple_of(8) {
        out.push(0);
    }
    let inner_start = out.len();
    for glob in globs {
        while !(base + out.len()).is_multiple_of(8) {
            out.push(0);
        }
        // 0 = a shell glob, 1 = a mime type.
        out.extend_from_slice(&0u32.to_le_bytes());
        marshal_string_at(out, base, glob);
    }
    let inner_len = (out.len() - inner_start) as u32;
    out[inner_len_at..inner_len_at + 4].copy_from_slice(&inner_len.to_le_bytes());

    let len = (out.len() - array_start) as u32;
    out[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
}

/// A header field: code, variant signature, value. Structs in `a(yv)` are
/// 8-aligned, and the field array starts 16 bytes into the message, which is
/// already a multiple of 8 — so the buffer's own offsets are the real ones.
fn push_field(out: &mut Vec<u8>, code: u8, sig: char, value: &str) {
    pad_to(out, 8);
    out.push(code);
    marshal_signature(out, &sig.to_string());
    marshal_string(out, value);
}

/// The one header field whose value is a number rather than a string: the
/// serial a reply is a reply *to*.
fn push_u32_field(out: &mut Vec<u8>, code: u8, value: u32) {
    pad_to(out, 8);
    out.push(code);
    marshal_signature(out, "u");
    pad_to(out, 4);
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_signature_field(out: &mut Vec<u8>, sig: &str) {
    pad_to(out, 8);
    out.push(F_SIGNATURE);
    marshal_signature(out, "g");
    marshal_signature(out, sig);
}

/// A per-call token. Only has to be unique within this process's connection,
/// and has to be a valid D-Bus path element (letters, digits, underscore).
fn token() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "dlv_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

// ── Unmarshaling ──────────────────────────────────────────────────────────

pub struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Reader<'a> {
        Reader { bytes, pos: 0 }
    }

    fn need(&self, n: usize) -> Result<(), String> {
        if self.pos + n > self.bytes.len() {
            return Err("truncated D-Bus message".into());
        }
        Ok(())
    }

    fn align(&mut self, to: usize) -> Result<(), String> {
        self.pos = (self.pos + to - 1) & !(to - 1);
        Ok(())
    }

    fn u8(&mut self) -> Result<u8, String> {
        self.need(1)?;
        let b = self.bytes[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn u32(&mut self) -> Result<u32, String> {
        self.align(4)?;
        self.need(4)?;
        let v = u32_at(self.bytes, self.pos)?;
        self.pos += 4;
        Ok(v)
    }

    pub fn string(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        self.need(len + 1)?;
        let s = String::from_utf8_lossy(&self.bytes[self.pos..self.pos + len]).into_owned();
        self.pos += len + 1;
        Ok(s)
    }

    fn object_path(&mut self) -> Result<String, String> {
        self.string()
    }

    fn signature(&mut self) -> Result<String, String> {
        let len = self.u8()? as usize;
        self.need(len + 1)?;
        let s = String::from_utf8_lossy(&self.bytes[self.pos..self.pos + len]).into_owned();
        self.pos += len + 1;
        Ok(s)
    }

    /// The `a{sv}` of a `Response`, looking for `uris` and ignoring the rest.
    fn results_uris(&mut self) -> Result<Vec<String>, String> {
        let len = self.u32()? as usize;
        self.align(8)?;
        let end = self.pos + len;
        if end > self.bytes.len() {
            return Err("truncated results dictionary".into());
        }
        let mut uris = Vec::new();
        while self.pos < end {
            self.align(8)?;
            if self.pos >= end {
                break;
            }
            let key = self.string()?;
            let sig = self.signature()?;
            if key == "uris" && sig == "as" {
                uris = self.string_array()?;
            } else {
                self.skip(&sig)?;
            }
        }
        self.pos = end;
        Ok(uris)
    }

    fn string_array(&mut self) -> Result<Vec<String>, String> {
        let len = self.u32()? as usize;
        let end = self.pos + len;
        if end > self.bytes.len() {
            return Err("truncated string array".into());
        }
        let mut out = Vec::new();
        while self.pos < end {
            out.push(self.string()?);
        }
        self.pos = end;
        Ok(out)
    }

    /// Step over a value of `sig` without interpreting it. Enough of the type
    /// system to get past anything the portal is likely to include.
    fn skip(&mut self, sig: &str) -> Result<(), String> {
        self.skip_nested(sig, 0)
    }

    /// [`Reader::skip`], `depth` variants and structs down.
    fn skip_nested(&mut self, sig: &str, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("D-Bus value nested too deeply".into());
        }
        let mut chars = sig.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                'y' => {
                    self.u8()?;
                }
                'b' | 'u' | 'i' => {
                    self.u32()?;
                }
                'n' | 'q' => {
                    self.align(2)?;
                    self.need(2)?;
                    self.pos += 2;
                }
                'x' | 't' | 'd' => {
                    self.align(8)?;
                    self.need(8)?;
                    self.pos += 8;
                }
                's' | 'o' => {
                    self.string()?;
                }
                'g' => {
                    self.signature()?;
                }
                'v' => {
                    let inner = self.signature()?;
                    self.skip_nested(&inner, depth + 1)?;
                }
                'a' => {
                    let element: String = take_one_type(&mut chars);
                    let len = self.u32()? as usize;
                    if element.starts_with('(')
                        || element.starts_with('{')
                        || matches!(element.as_str(), "x" | "t" | "d")
                    {
                        self.align(8)?;
                    }
                    self.need(len)?;
                    self.pos += len;
                }
                '(' | '{' => {
                    self.align(8)?;
                    // The rest of this struct is skipped element by element;
                    // `take_one_type` above is what keeps arrays of them whole,
                    // so reaching here means a bare struct in a variant.
                    let mut open = 1;
                    let mut inner = String::new();
                    for c in chars.by_ref() {
                        match c {
                            '(' | '{' => open += 1,
                            ')' | '}' => {
                                open -= 1;
                                if open == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        inner.push(c);
                    }
                    self.skip_nested(&inner, depth + 1)?;
                }
                other => return Err(format!("unhandled D-Bus type '{other}'")),
            }
        }
        Ok(())
    }
}

/// Pull one complete type off the front of a signature — `s`, or `(us)`, or
/// `a{sv}` — so an array knows what its elements are.
fn take_one_type(chars: &mut std::iter::Peekable<std::str::Chars>) -> String {
    let mut out = String::new();
    loop {
        let Some(c) = chars.next() else { return out };
        out.push(c);
        match c {
            'a' => continue,
            '(' | '{' => {
                let mut depth = 1;
                for c in chars.by_ref() {
                    out.push(c);
                    match c {
                        '(' | '{' => depth += 1,
                        ')' | '}' => {
                            depth -= 1;
                            if depth == 0 {
                                return out;
                            }
                        }
                        _ => {}
                    }
                }
                return out;
            }
            _ => return out,
        }
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| "truncated D-Bus message".to_string())
}

fn u32_be_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or_else(|| "truncated D-Bus message".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real thing, against the real session bus — ignored by default
    /// because it opens the desktop's file chooser and waits for a human.
    /// `cargo test -p dlv-app -- --ignored the_portal` to drive it by hand.
    #[test]
    #[ignore]
    fn the_bus_says_hello() {
        Bus::connect().map(|_| ()).expect("connect");
    }

    #[test]
    #[ignore]
    fn the_portal_answers_a_real_request() {
        let picked = pick_file("delightviewer test", &["png", "jpg"]).expect("portal");
        println!("picked: {picked:?}");
    }

    #[test]
    fn bus_addresses_resolve_to_a_socket() {
        assert_eq!(
            socket_path("unix:path=/run/user/1000/bus").as_deref(),
            Ok("/run/user/1000/bus")
        );
        assert_eq!(
            socket_path("unix:path=/run/user/1000/bus,guid=abc").as_deref(),
            Ok("/run/user/1000/bus")
        );
        assert!(socket_path("tcp:host=localhost,port=1").is_err());
        assert!(socket_path("unix:abstract=/tmp/dbus-x").is_err());
    }

    #[test]
    fn file_uris_come_back_as_paths() {
        assert_eq!(
            uri_to_path("file:///home/b/a%20photo.png"),
            Ok(PathBuf::from("/home/b/a photo.png"))
        );
        assert_eq!(
            uri_to_path("file:///tmp/plain.jpg"),
            Ok(PathBuf::from("/tmp/plain.jpg"))
        );
        // A percent that is not an escape is just a percent.
        assert_eq!(
            uri_to_path("file:///tmp/100%.png"),
            Ok(PathBuf::from("/tmp/100%.png"))
        );
        assert!(uri_to_path("smb://server/share/x.png").is_err());
    }

    #[test]
    fn a_string_marshals_with_its_length_and_nul() {
        let mut out = Vec::new();
        marshal_string(&mut out, "hi");
        assert_eq!(out, vec![2, 0, 0, 0, b'h', b'i', 0]);
    }

    /// The message reader has to survive its own writer: a call this client
    /// built must parse back to the header fields it put in.
    #[test]
    fn a_marshaled_call_round_trips_through_the_reader() {
        let mut fields = Vec::new();
        push_field(&mut fields, F_PATH, 'o', "/org/freedesktop/portal/desktop");
        push_field(&mut fields, F_MEMBER, 's', "OpenFile");
        push_field(
            &mut fields,
            F_INTERFACE,
            's',
            "org.freedesktop.portal.FileChooser",
        );
        push_signature_field(&mut fields, "ssa{sv}");
        let mut msg = Message::default();
        parse_header_fields(&fields, &mut msg).expect("parse");
        assert_eq!(msg.path.as_deref(), Some("/org/freedesktop/portal/desktop"));
        assert_eq!(msg.member.as_deref(), Some("OpenFile"));
    }

    /// The `Response` body — `(ua{sv})` with a `uris` array — is the one shape
    /// the whole feature depends on reading correctly.
    #[test]
    fn a_response_body_yields_its_uris() {
        // Hand-marshaled `0, {'uris': <['file:///tmp/a.png']>}`.
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes()); // response code

        let mut dict = Vec::new();
        let base = body.len() + 4;
        marshal_string_at(&mut dict, base, "uris");
        marshal_signature(&mut dict, "as");
        // The `as` inside the variant.
        while !(base + dict.len()).is_multiple_of(4) {
            dict.push(0);
        }
        let len_at = dict.len();
        dict.extend_from_slice(&0u32.to_le_bytes());
        let start = dict.len();
        marshal_string_at(&mut dict, base, "file:///tmp/a.png");
        let len = (dict.len() - start) as u32;
        dict[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());

        body.extend_from_slice(&(dict.len() as u32).to_le_bytes());
        while !body.len().is_multiple_of(8) {
            body.push(0);
        }
        body.extend_from_slice(&dict);

        let mut r = Reader::new(&body);
        assert_eq!(r.u32(), Ok(0));
        assert_eq!(r.results_uris(), Ok(vec!["file:///tmp/a.png".to_string()]));
    }

    // ── The service side (`mpris.rs`) ───────────────────────────────────────

    /// A variant is its signature followed by its value, each on its own
    /// alignment — the one rule every property answer is built out of.
    #[test]
    fn a_variant_carries_its_signature_then_its_value() {
        let mut out = Vec::new();
        Val::Str("hi".into()).marshal_variant(&mut out);
        // `1 's' 0`, one pad byte to reach 4, then the string.
        assert_eq!(out, vec![1, b's', 0, 0, 2, 0, 0, 0, b'h', b'i', 0]);

        // A double is 8-aligned, so its three signature bytes are followed by
        // five of padding — the case a naive marshaler gets wrong.
        let mut out = Vec::new();
        Val::F64(1.0).marshal_variant(&mut out);
        assert_eq!(out.len(), 16);
        assert_eq!(&out[..3], &[1, b'd', 0]);
        assert_eq!(&out[8..], &1.0f64.to_le_bytes());

        // `b` is a *u32* on the wire, not a byte.
        let mut out = Vec::new();
        Val::Bool(true).marshal_variant(&mut out);
        assert_eq!(out, vec![1, b'b', 0, 0, 1, 0, 0, 0]);
    }

    /// `a{sv}` with an `a{sv}` inside it — `GetAll`'s answer, which carries
    /// `Metadata`. Read back key by key: `skip` is alignment-aware, so landing
    /// exactly on the end is the proof that every entry was padded correctly.
    #[test]
    fn a_property_dictionary_reads_back_entry_by_entry() {
        let dict = Val::Dict(vec![
            ("PlaybackStatus".into(), Val::Str("Playing".into())),
            (
                "Metadata".into(),
                Val::Dict(vec![
                    (
                        "mpris:trackid".into(),
                        Val::Path("/org/mpris/MediaPlayer2/track/1".into()),
                    ),
                    ("xesam:title".into(), Val::Str("k-clip-3s.mp4".into())),
                    ("mpris:length".into(), Val::I64(3_000_000)),
                ]),
            ),
            ("Rate".into(), Val::F64(1.0)),
            ("CanPlay".into(), Val::Bool(true)),
            ("SupportedUriSchemes".into(), Val::Strs(vec!["file".into()])),
        ]);
        let mut body = Vec::new();
        dict.marshal(&mut body);
        // A body is 8-aligned in the message, and so is this buffer's start.
        assert!(body.len().is_multiple_of(8) || !body.is_empty());

        let mut r = Reader::new(&body);
        let len = r.u32().expect("length") as usize;
        r.align(8).expect("align");
        let end = r.pos + len;
        assert_eq!(end, body.len(), "the length word must cover the contents");
        let mut keys = Vec::new();
        while r.pos < end {
            r.align(8).expect("align");
            let key = r.string().expect("key");
            let sig = r.signature().expect("signature");
            r.skip(&sig).expect("value");
            keys.push((key, sig));
        }
        assert_eq!(r.pos, end, "an entry was mis-aligned");
        assert_eq!(
            keys,
            vec![
                ("PlaybackStatus".to_string(), "s".to_string()),
                ("Metadata".to_string(), "a{sv}".to_string()),
                ("Rate".to_string(), "d".to_string()),
                ("CanPlay".to_string(), "b".to_string()),
                ("SupportedUriSchemes".to_string(), "as".to_string()),
            ]
        );
    }

    /// An empty array is a length of zero and nothing else — the
    /// `invalidated_properties` of every `PropertiesChanged` this viewer sends.
    #[test]
    fn an_empty_array_is_just_its_length() {
        let mut out = Vec::new();
        Val::Strs(Vec::new()).marshal(&mut out);
        assert_eq!(out, vec![0, 0, 0, 0]);
    }

    /// A method return has to name the serial it answers and the client it
    /// answers to, or the caller waits for its timeout instead.
    #[test]
    fn a_method_return_names_its_caller_and_its_serial() {
        let call = Message {
            kind: MSG_METHOD_CALL,
            serial: 4242,
            sender: Some(":1.57".into()),
            ..Message::default()
        };
        let mut fields = Vec::new();
        push_u32_field(&mut fields, F_REPLY_SERIAL, call.serial);
        push_field(
            &mut fields,
            F_DESTINATION,
            's',
            call.sender.as_deref().expect("sender"),
        );
        push_signature_field(&mut fields, "v");
        let mut body = Vec::new();
        Val::Str("Playing".into()).marshal_variant(&mut body);
        let encoded = encode_message(MSG_METHOD_RETURN, NO_REPLY_EXPECTED, 1, &fields, &body);

        let parsed = parse_message(&encoded).expect("parse");
        assert_eq!(parsed.kind, MSG_METHOD_RETURN);
        assert_eq!(parsed.reply_serial, Some(4242));
        assert_eq!(parsed.serial, 1);
        // The body survives the 8-byte gap between the fields and itself.
        assert_eq!(parsed.body, body);
    }

    /// A signal names its object, interface and member and nothing else — no
    /// destination, because it is a broadcast.
    #[test]
    fn a_signal_names_what_it_is_about() {
        let mut fields = Vec::new();
        push_field(&mut fields, F_PATH, 'o', "/org/mpris/MediaPlayer2");
        push_field(
            &mut fields,
            F_INTERFACE,
            's',
            "org.freedesktop.DBus.Properties",
        );
        push_field(&mut fields, F_MEMBER, 's', "PropertiesChanged");
        push_signature_field(&mut fields, "sa{sv}as");
        let mut body = Vec::new();
        Val::Str("org.mpris.MediaPlayer2.Player".into()).marshal(&mut body);
        Val::Dict(vec![("PlaybackStatus".into(), Val::Str("Paused".into()))]).marshal(&mut body);
        Val::Strs(Vec::new()).marshal(&mut body);
        let encoded = encode_message(MSG_SIGNAL, NO_REPLY_EXPECTED, 7, &fields, &body);

        let parsed = parse_message(&encoded).expect("parse");
        assert_eq!(parsed.kind, MSG_SIGNAL);
        assert!(!parsed.is_call());
        assert_eq!(parsed.path.as_deref(), Some("/org/mpris/MediaPlayer2"));
        assert_eq!(
            parsed.call(),
            ("org.freedesktop.DBus.Properties", "PropertiesChanged")
        );
        assert_eq!(parsed.reply_serial, None);
        // And the body reads back as the three arguments it was built from.
        let mut r = Reader::new(&parsed.body);
        assert_eq!(r.string().as_deref(), Ok("org.mpris.MediaPlayer2.Player"));
        r.skip("a{sv}").expect("changed");
        assert_eq!(r.u32(), Ok(0), "nothing invalidated");
    }

    /// An error is a reply too: same serial, plus a name and a sentence.
    #[test]
    fn an_error_reply_carries_its_name() {
        let call = Message {
            kind: MSG_METHOD_CALL,
            serial: 9,
            sender: Some(":1.2".into()),
            ..Message::default()
        };
        let mut fields = Vec::new();
        push_u32_field(&mut fields, F_REPLY_SERIAL, call.serial);
        push_field(
            &mut fields,
            F_ERROR_NAME,
            's',
            "org.freedesktop.DBus.Error.PropertyReadOnly",
        );
        push_signature_field(&mut fields, "s");
        let mut body = Vec::new();
        marshal_string(&mut body, "read-only");
        let encoded = encode_message(MSG_ERROR, NO_REPLY_EXPECTED, 3, &fields, &body);

        let parsed = parse_message(&encoded).expect("parse");
        assert_eq!(parsed.kind, MSG_ERROR);
        assert_eq!(parsed.reply_serial, Some(9));
        assert_eq!(
            parsed.error_text(),
            "org.freedesktop.DBus.Error.PropertyReadOnly: read-only"
        );
    }

    /// The two-string body of `Properties.Get`, which is the only *incoming*
    /// body this service has to understand.
    #[test]
    fn a_property_get_body_yields_its_two_names() {
        let mut body = Vec::new();
        marshal_string(&mut body, "org.mpris.MediaPlayer2.Player");
        marshal_string(&mut body, "PlaybackStatus");
        let mut r = Reader::new(&body);
        assert_eq!(r.string().as_deref(), Ok("org.mpris.MediaPlayer2.Player"));
        assert_eq!(r.string().as_deref(), Ok("PlaybackStatus"));
    }

    /// Whatever comes off the bus, the reader returns: a mutated copy of each
    /// message this client reads is parsed, and its body read every way the
    /// client and the MPRIS service read one.
    #[test]
    fn corrupt_messages() {
        let mut seeds = Vec::new();

        // The portal's `Response`: a code and the results dictionary.
        let mut fields = Vec::new();
        push_field(
            &mut fields,
            F_PATH,
            'o',
            "/org/freedesktop/portal/desktop/request/1_2/t",
        );
        push_field(
            &mut fields,
            F_INTERFACE,
            's',
            "org.freedesktop.portal.Request",
        );
        push_field(&mut fields, F_MEMBER, 's', "Response");
        push_field(&mut fields, F_SENDER, 's', ":1.9");
        push_signature_field(&mut fields, "ua{sv}");
        let mut body = 0u32.to_le_bytes().to_vec();
        Val::Dict(vec![
            (
                "uris".into(),
                Val::Strs(vec!["file:///tmp/a%20b.png".into()]),
            ),
            ("writable".into(), Val::Bool(true)),
            (
                "current_filter".into(),
                Val::Dict(vec![("Images".into(), Val::Strs(vec!["*.png".into()]))]),
            ),
        ])
        .marshal(&mut body);
        seeds.push(encode_message(
            MSG_SIGNAL,
            NO_REPLY_EXPECTED,
            4,
            &fields,
            &body,
        ));

        // An error reply.
        let mut fields = Vec::new();
        push_u32_field(&mut fields, F_REPLY_SERIAL, 3);
        push_field(
            &mut fields,
            F_ERROR_NAME,
            's',
            "org.freedesktop.DBus.Error.Failed",
        );
        push_signature_field(&mut fields, "s");
        let mut body = Vec::new();
        marshal_string(&mut body, "it failed");
        seeds.push(encode_message(
            MSG_ERROR,
            NO_REPLY_EXPECTED,
            5,
            &fields,
            &body,
        ));

        // A `Properties.Get` call to the MPRIS service.
        let mut fields = Vec::new();
        push_field(&mut fields, F_PATH, 'o', "/org/mpris/MediaPlayer2");
        push_field(
            &mut fields,
            F_INTERFACE,
            's',
            "org.freedesktop.DBus.Properties",
        );
        push_field(&mut fields, F_MEMBER, 's', "Get");
        push_field(
            &mut fields,
            F_DESTINATION,
            's',
            "org.mpris.MediaPlayer2.delightviewer",
        );
        push_signature_field(&mut fields, "ss");
        let mut body = Vec::new();
        marshal_string(&mut body, "org.mpris.MediaPlayer2.Player");
        marshal_string(&mut body, "Metadata");
        seeds.push(encode_message(MSG_METHOD_CALL, 0, 6, &fields, &body));

        // A `PropertiesChanged` signal, with every value type in it.
        let mut fields = Vec::new();
        push_field(&mut fields, F_PATH, 'o', "/org/mpris/MediaPlayer2");
        push_field(
            &mut fields,
            F_INTERFACE,
            's',
            "org.freedesktop.DBus.Properties",
        );
        push_field(&mut fields, F_MEMBER, 's', "PropertiesChanged");
        push_signature_field(&mut fields, "sa{sv}as");
        let mut body = Vec::new();
        Val::Str("org.mpris.MediaPlayer2.Player".into()).marshal(&mut body);
        Val::Dict(vec![
            ("Position".into(), Val::I64(12)),
            ("Rate".into(), Val::F64(1.0)),
            ("mpris:trackid".into(), Val::Path("/t/1".into())),
        ])
        .marshal(&mut body);
        Val::Strs(vec!["Volume".into()]).marshal(&mut body);
        seeds.push(encode_message(
            MSG_SIGNAL,
            NO_REPLY_EXPECTED,
            7,
            &fields,
            &body,
        ));

        crate::corrupt::fuzz("messages", 4000, seeds, false, |bytes| {
            let _ = frame_len(bytes);
            let Ok(msg) = parse_message(bytes) else {
                return;
            };
            let _ = (msg.call(), msg.is_call(), msg.error_text());
            let mut r = Reader::new(&msg.body);
            if r.u32().is_ok() {
                if let Ok(uris) = r.results_uris() {
                    for uri in uris {
                        let _ = uri_to_path(&uri);
                    }
                }
            }
            let mut r = Reader::new(&msg.body);
            let _ = (r.string(), r.string());
            let _ = Reader::new(&msg.body).skip("sa{sv}as");
        });
    }

    /// `k` variants, each holding the next, around one byte.
    fn nested_variants(k: usize) -> Vec<u8> {
        let mut out = [1, b'v', 0].repeat(k);
        out.extend_from_slice(&[1, b'y', 0, 7]);
        out
    }

    /// Variants inside variants are followed 64 deep and no further, and a
    /// message made of nothing else is an error rather than a stack overflow.
    #[test]
    fn nesting_is_capped_at_sixty_four() {
        assert_eq!(Reader::new(&nested_variants(63)).skip("v"), Ok(()));
        assert_eq!(
            Reader::new(&nested_variants(64)).skip("v"),
            Err("D-Bus value nested too deeply".to_string())
        );
        assert!(Reader::new(&nested_variants(1_000_000)).skip("v").is_err());
        // Structs count the same way.
        let deep = format!("{}y{}", "(".repeat(70), ")".repeat(70));
        assert!(Reader::new(&[0u8; 8]).skip(&deep).is_err());
        let shallow = format!("{}y{}", "(".repeat(10), ")".repeat(10));
        assert_eq!(Reader::new(&[0u8; 8]).skip(&shallow), Ok(()));
    }

    /// A message that frames but does not parse is stepped over and the next
    /// one is read; a header that cannot be measured ends the connection.
    #[test]
    fn an_unreadable_message_is_skipped_and_the_connection_goes_on() {
        let (ours, mut theirs) = UnixStream::pair().expect("pair");
        ours.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut bus = Bus {
            sock: ours,
            serial: 0,
            buf: Vec::new(),
        };
        let mut wire = Vec::new();
        // Big-endian, with an 8-byte body.
        wire.extend_from_slice(&[BE, MSG_SIGNAL, 0, 1, 0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 0]);
        wire.extend_from_slice(&[0xaa; 8]);
        // A header field nested a hundred variants deep.
        let mut fields = vec![0x50];
        fields.extend_from_slice(&nested_variants(100));
        wire.extend(encode_message(
            MSG_SIGNAL,
            NO_REPLY_EXPECTED,
            2,
            &fields,
            &[],
        ));
        // A header field of a type the reader does not handle (a unix fd).
        let fields = [0x51, 1, b'h', 0, 0, 0, 0, 0];
        wire.extend(encode_message(
            MSG_SIGNAL,
            NO_REPLY_EXPECTED,
            3,
            &fields,
            &[],
        ));
        // And then one it does.
        let mut fields = Vec::new();
        push_field(&mut fields, F_MEMBER, 's', "Ping");
        wire.extend(encode_message(
            MSG_SIGNAL,
            NO_REPLY_EXPECTED,
            4,
            &fields,
            &[],
        ));
        // Then sixteen bytes that are not a D-Bus header at all.
        wire.extend_from_slice(b"XXXXXXXXXXXXXXXX");
        theirs.write_all(&wire).expect("write");

        let msg = bus.read_message().expect("the readable message");
        assert_eq!(msg.serial, 4);
        assert_eq!(msg.member.as_deref(), Some("Ping"));
        assert_eq!(
            bus.read_message().err(),
            Some("not a D-Bus message".to_string())
        );
    }

    /// A key this client does not care about must be stepped over, not choked
    /// on — the portal is free to add results at any time.
    #[test]
    fn unknown_result_keys_are_skipped() {
        let mut chars = "a(us)s".chars().peekable();
        assert_eq!(take_one_type(&mut chars), "a(us)");
        assert_eq!(take_one_type(&mut chars), "s");
        let mut chars = "a{sv}".chars().peekable();
        assert_eq!(take_one_type(&mut chars), "a{sv}");
    }
}
