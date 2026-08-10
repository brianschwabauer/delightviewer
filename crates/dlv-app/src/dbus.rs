//! Just enough D-Bus to ask the desktop for a file.
//!
//! `o` opens the **system's own** file chooser, which on the freedesktop stack
//! means `org.freedesktop.portal.Desktop`'s `FileChooser.OpenFile`. Going
//! through the portal rather than drawing a picker is the whole point: it is
//! the dialog the rest of the desktop uses, it honours whatever the user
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

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Little-endian, which is what every machine this runs on is.
const LE: u8 = b'l';

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

// Header field codes (§ message protocol).
const F_PATH: u8 = 1;
const F_INTERFACE: u8 = 2;
const F_MEMBER: u8 = 3;
const F_ERROR_NAME: u8 = 4;
const F_DESTINATION: u8 = 6;
const F_SIGNATURE: u8 = 8;

/// A dialog nobody ever answers must not pin a thread for the life of the
/// process. Generous on purpose: the picker is a human at a file manager.
const DIALOG_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Open the desktop's file chooser and block until it is answered.
///
/// `Ok(None)` is the user cancelling, which is not an error and must not be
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
fn file_uri(path: &std::path::Path) -> String {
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

struct Bus {
    sock: UnixStream,
    serial: u32,
    /// Anything read past the end of one message, kept for the next.
    buf: Vec<u8>,
}

impl Bus {
    fn connect() -> Result<Bus, String> {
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
    /// Response codes are the portal's own: 0 chose something, 1 cancelled,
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
                log::debug!("portal: response {code} (cancelled)");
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

        // The header's field array, itself a marshalled `a(yv)`.
        let mut fields = Vec::new();
        push_field(&mut fields, F_PATH, 'o', path);
        push_field(&mut fields, F_DESTINATION, 's', destination);
        push_field(&mut fields, F_INTERFACE, 's', interface);
        push_field(&mut fields, F_MEMBER, 's', member);
        if let Some(sig) = signature {
            push_signature_field(&mut fields, sig);
        }

        let mut out = Vec::with_capacity(128 + body.len());
        out.push(LE);
        out.push(MSG_METHOD_CALL);
        out.push(0); // no flags: we want the reply
        out.push(1); // protocol version
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        out.extend_from_slice(&fields);
        // The body starts on an 8-byte boundary, whatever the fields left.
        pad_to(&mut out, 8);
        out.extend_from_slice(body);

        self.sock
            .write_all(&out)
            .map_err(|e| format!("writing to the bus: {e}"))?;
        Ok(serial)
    }

    /// Read exactly one message off the wire.
    fn read_message(&mut self) -> Result<Message, String> {
        // The fixed header is 16 bytes; the field array's length is the last
        // 4 of them, which is what makes the rest measurable.
        self.fill(16)?;
        if self.buf[0] != LE {
            return Err("big-endian message from the bus (unsupported)".into());
        }
        let kind = self.buf[1];
        let body_len = u32_at(&self.buf, 4)? as usize;
        let fields_len = u32_at(&self.buf, 12)? as usize;
        let fields_end = 16 + fields_len;
        let body_start = (fields_end + 7) & !7;
        let total = body_start + body_len;
        if total > 64 * 1024 * 1024 {
            return Err("absurd message length from the bus".into());
        }
        self.fill(total)?;

        let mut msg = Message {
            kind,
            body: self.buf[body_start..total].to_vec(),
            ..Message::default()
        };
        parse_header_fields(&self.buf[16..fields_end], &mut msg)?;
        // Anything the socket handed over past this message belongs to the
        // next one.
        self.buf.drain(..total);
        Ok(msg)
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
struct Message {
    kind: u8,
    path: Option<String>,
    member: Option<String>,
    error_name: Option<String>,
    reply_serial: Option<u32>,
    body: Vec<u8>,
}

impl Message {
    fn error_text(&self) -> String {
        let name = self.error_name.clone().unwrap_or_default();
        // An error's body starts with a human-readable string, when it has one.
        match Reader::new(&self.body).string() {
            Ok(text) if !text.is_empty() => format!("{name}: {text}"),
            _ => name,
        }
    }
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
            (F_MEMBER, "s") => msg.member = Some(r.string()?),
            (F_ERROR_NAME, "s") => msg.error_name = Some(r.string()?),
            (5, "u") => msg.reply_serial = Some(r.u32()?),
            // Everything else (sender, destination, signature, unix fds) is
            // read past rather than understood — a field this client does not
            // use must not be able to fail a message it otherwise could parse.
            (_, sig) => r.skip(sig)?,
        }
    }
    Ok(())
}

// ── Marshalling ────────────────────────────────────────────────────────────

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

/// `as` — an array of strings, at the top level of a body.
///
/// The length word counts the array's *contents* and nothing else, and the
/// first element starts right after it: strings are 4-aligned and the length
/// word leaves the buffer 4-aligned, so unlike the dictionary above there is
/// no padding to back-patch around.
fn marshal_string_array(out: &mut Vec<u8>, items: &[String]) {
    pad_to(out, 4);
    let len_at = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    let start = out.len();
    for item in items {
        marshal_string(out, item);
    }
    let len = (out.len() - start) as u32;
    out[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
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

// ── Unmarshalling ──────────────────────────────────────────────────────────

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Reader<'a> {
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

    fn string(&mut self) -> Result<String, String> {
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
                    self.skip(&inner)?;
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
                    let mut depth = 1;
                    let mut inner = String::new();
                    for c in chars.by_ref() {
                        match c {
                            '(' | '{' => depth += 1,
                            ')' | '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        inner.push(c);
                    }
                    self.skip(&inner)?;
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
    fn a_marshalled_call_round_trips_through_the_reader() {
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
        // Hand-marshalled `0, {'uris': <['file:///tmp/a.png']>}`.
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
