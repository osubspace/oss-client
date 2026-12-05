//! Recording a session to an `.ossr` replay, and playing one back.
//!
//! The recorder appends records as the game runs (uncompressed, so a recording cut
//! short by a crash still plays up to its last complete record): metadata, every game
//! packet received and sent, and the map and LVZ files. It also notes the server clock
//! when recording starts (`server_ticks` metadata), so playback can rebuild the
//! server's time line.
//!
//! Playback is a [`crate::Session`] made with [`crate::Session::playback`]: it never
//! touches the network, and [`Player`] feeds it the records due at each moment of the
//! recording.

use std::io::Write;
use std::path::Path;

use oss_formats::replay::{FLAG_COMPRESSED, Record, RecordKind, Replay, header, write_record};

/// Writes a replay file as the session runs.
pub struct Recorder {
    out: Box<dyn Write + Send>,
    start_ms: u64,
    failed: bool,
    buf: Vec<u8>,
    /// When [`Recorder::flush_now_and_then`] last pushed the file out.
    flushed_ms: u64,
}

/// How often [`Recorder::flush_now_and_then`] pushes the recording to the file.
pub const FLUSH_EVERY_MS: u64 = 1000;

/// What replaces a recorded password. A marker rather than zeros, so a reader of
/// the file can tell the field was redacted instead of wondering whether the
/// player left it blank. Exactly [`PASSWORD_LEN`] bytes, so nothing shifts.
const PASSWORD_MARKER: &[u8; 32] = b"[password redacted on recording]";

/// Offset and length of the password in a login packet. `0x09` and `0x24` share
/// the prefix: kind, flags, then a 32-byte name, then the password.
const PASSWORD_AT: usize = 34;
const PASSWORD_LEN: usize = 32;

/// A copy of `data` with the password blanked, when `data` is a login.
///
/// A replay is the natural thing to attach to a bug report or hand to someone
/// else, and the login packet carries the password as the client sent it -- in
/// clear, for a VIE login or a Continuum one without a biller identity. Recording
/// it verbatim turns a debugging aid into a credential leak, and nothing about
/// the file would warn anyone. Nothing replays a login, so removing it costs the
/// recording nothing.
fn redacted_login(data: &[u8]) -> Option<Vec<u8>> {
    let kind = *data.first()?;
    if kind != oss_proto::c2s::kind::LOGIN && kind != oss_proto::c2s::kind::CONT_LOGIN {
        return None;
    }
    if data.len() < PASSWORD_AT + PASSWORD_LEN {
        return None;
    }
    let mut safe = data.to_vec();
    safe[PASSWORD_AT..PASSWORD_AT + PASSWORD_LEN].copy_from_slice(PASSWORD_MARKER);
    Some(safe)
}

/// Chat commands whose words after the command name can be a password, in
/// lower case: the player's own (`?password=new`, and `?passwd` or
/// `?local_password` on zones that keep their own), a squad's
/// (`?squadcreate=squad:password`, `?squadjoin=squad:password`,
/// `?squadpassword=new`) and a staff group's (`?grplogin group password`).
/// Add any other command that takes one here.
const SECRET_COMMANDS: &[&str] = &[
    "password",
    "passwd",
    "local_password",
    "squadcreate",
    "squadjoin",
    "squadpassword",
    "grplogin",
];

/// What replaces the words after such a command's name.
const COMMAND_MARKER: &[u8] = b" [redacted on recording]";

/// Offset of the text in a chat packet: kind, chat type, sound, then a 2-byte
/// target.
const CHAT_TEXT_AT: usize = 5;

/// A copy of `data` with the words after the command name blanked, when `data`
/// is a chat command that can carry a password -- typed publicly, to a team or
/// to a player (`?cmd`, `*cmd`), or sent to a player in another zone
/// (`:name:?cmd`). The name is kept, so a reader can tell which command it was.
fn redacted_chat(data: &[u8]) -> Option<Vec<u8>> {
    if data.first() != Some(&oss_proto::c2s::kind::CHAT) || data.len() <= CHAT_TEXT_AT {
        return None;
    }
    let end = data[CHAT_TEXT_AT..]
        .iter()
        .position(|&b| b == 0)
        .map_or(data.len(), |n| CHAT_TEXT_AT + n);
    let text = &data[CHAT_TEXT_AT..end];
    // A command to a player in another zone follows the second ':'.
    let from = if data[1] == oss_proto::common::chat_type::REMOTE_PRIVATE {
        let mut colons = text.iter().enumerate().filter(|&(_, &b)| b == b':');
        match (colons.next(), colons.next()) {
            (Some((0, _)), Some((n, _))) => n + 1,
            _ => return None,
        }
    } else {
        0
    };
    let command = &text[from..];
    if !matches!(command.first(), Some(b'?' | b'*')) {
        return None;
    }
    let name_len = command[1..]
        .iter()
        .position(|&b| b == b'=' || b == b' ')
        .unwrap_or(command.len() - 1);
    let name = &command[1..1 + name_len];
    if !SECRET_COMMANDS
        .iter()
        .any(|s| s.as_bytes().eq_ignore_ascii_case(name))
    {
        return None;
    }
    let keep = CHAT_TEXT_AT + from + 1 + name_len;
    if keep == end {
        return None;
    }
    let mut safe = data[..keep].to_vec();
    safe.extend_from_slice(COMMAND_MARKER);
    safe.push(0);
    Some(safe)
}

/// What the registration form's real-name field holds on a recording.
const FORM_MARKER: &[u8] = b"[form redacted on recording]";

/// A copy of `data` with everything blanked but its kind, when `data` is the
/// registration form: a real name, an e-mail address, a town, and the owner and
/// hardware the computer reports. The real-name field says it was blanked; the
/// length is kept. Only a whole form: the client sends no other.
fn redacted_form(data: &[u8]) -> Option<Vec<u8>> {
    if data.first() != Some(&oss_proto::c2s::kind::REGISTRATION)
        || data.len() != oss_proto::c2s::Registration::LEN
    {
        return None;
    }
    let mut safe = vec![0u8; data.len()];
    safe[0] = data[0];
    let n = FORM_MARKER.len().min(data.len() - 1);
    safe[1..1 + n].copy_from_slice(&FORM_MARKER[..n]);
    Some(safe)
}

/// A copy of `data` fit for a recording, when it carries a password or the
/// player's own details: a login, a chat command that can carry a password, or
/// the registration form.
fn redacted(data: &[u8]) -> Option<Vec<u8>> {
    redacted_login(data)
        .or_else(|| redacted_chat(data))
        .or_else(|| redacted_form(data))
}

impl Recorder {
    /// Starts a recording into `out` at session time `now_ms`, with `meta` key/value
    /// pairs (zone, arena, player, client, started...).
    pub fn new(
        mut out: Box<dyn Write + Send>,
        now_ms: u64,
        meta: &[(&str, &str)],
    ) -> std::io::Result<Self> {
        out.write_all(&header(0))?;
        let mut r = Self {
            out,
            start_ms: now_ms,
            failed: false,
            buf: Vec::new(),
            flushed_ms: now_ms,
        };
        for (k, v) in meta {
            r.meta(now_ms, k, v);
        }
        Ok(r)
    }

    /// A recording into a new file at `path`.
    pub fn create(path: &Path, now_ms: u64, meta: &[(&str, &str)]) -> std::io::Result<Self> {
        let file = std::fs::File::create(path)?;
        Self::new(Box::new(std::io::BufWriter::new(file)), now_ms, meta)
    }

    fn time(&self, now_ms: u64) -> u32 {
        now_ms.saturating_sub(self.start_ms).min(u32::MAX as u64) as u32
    }

    fn write(&mut self, kind: RecordKind, now_ms: u64, data: &[u8]) {
        if self.failed {
            return;
        }
        let time = self.time(now_ms);
        self.buf.clear();
        write_record(&mut self.buf, kind, time, data);
        if let Err(e) = self.out.write_all(&self.buf) {
            log::warn!("replay recording stopped: {e}");
            self.failed = true;
        }
    }

    pub fn meta(&mut self, now_ms: u64, key: &str, value: &str) {
        let r = Record::meta(self.time(now_ms), key, value);
        self.write(RecordKind::Meta, now_ms, &r.data);
    }

    pub fn server_packet(&mut self, now_ms: u64, data: &[u8]) {
        self.write(RecordKind::ServerPacket, now_ms, data);
    }

    pub fn client_packet(&mut self, now_ms: u64, data: &[u8]) {
        match redacted(data) {
            Some(safe) => self.write(RecordKind::ClientPacket, now_ms, &safe),
            None => self.write(RecordKind::ClientPacket, now_ms, data),
        }
    }

    pub fn file(&mut self, now_ms: u64, name: &str, contents: &[u8]) {
        let r = Record::file(self.time(now_ms), name.as_bytes(), contents);
        self.write(RecordKind::File, now_ms, &r.data);
    }

    pub fn marker(&mut self, now_ms: u64, text: &str) {
        self.write(RecordKind::Marker, now_ms, text.as_bytes());
    }

    /// [`Recorder::flush`], once [`FLUSH_EVERY_MS`] has passed since it last
    /// did: often enough that a crash loses at most that much of the recording,
    /// without a write to the disk on the game's thread each time the client
    /// sends. The file is flushed in full when the recording ends.
    pub fn flush_now_and_then(&mut self, now_ms: u64) {
        if now_ms.saturating_sub(self.flushed_ms) >= FLUSH_EVERY_MS {
            self.flush();
            self.flushed_ms = now_ms;
        }
    }

    /// Pushes buffered records to the file.
    pub fn flush(&mut self) {
        if !self.failed && self.out.flush().is_err() {
            self.failed = true;
        }
    }

    /// Whether writing has failed (the recording stopped).
    pub fn failed(&self) -> bool {
        self.failed
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.out.flush();
    }
}

/// Reads a replay and hands out its records by time.
pub struct Player {
    pub replay: Replay,
    next: usize,
}

impl Player {
    pub fn open(path: &Path) -> Result<Self, String> {
        let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_bytes(&data).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn from_bytes(data: &[u8]) -> Result<Self, String> {
        let replay = Replay::parse(data).map_err(|e| e.to_string())?;
        if replay.truncated {
            log::warn!("the replay was cut short; playing what's there");
        }
        Ok(Self { replay, next: 0 })
    }

    /// Records due by `time_ms` (milliseconds into the recording) not yet handed out.
    pub fn due(&mut self, time_ms: u32) -> &[Record] {
        let start = self.next;
        while self
            .replay
            .records
            .get(self.next)
            .is_some_and(|r| r.time_ms <= time_ms)
        {
            self.next += 1;
        }
        &self.replay.records[start..self.next]
    }

    /// Every record has been handed out.
    pub fn finished(&self) -> bool {
        self.next >= self.replay.records.len()
    }

    /// A file the replay carries (map or LVZ), by name.
    pub fn file(&self, name: &str) -> Option<&[u8]> {
        self.replay
            .files()
            .find(|(n, _)| String::from_utf8_lossy(n).eq_ignore_ascii_case(name))
            .map(|(_, data)| data)
    }

    pub fn duration_ms(&self) -> u32 {
        self.replay.duration_ms()
    }
}

/// Whether a replay file is compressed (for information only; both kinds play).
pub fn is_compressed(data: &[u8]) -> bool {
    data.len() >= 6 && u16::from_le_bytes([data[4], data[5]]) & FLAG_COMPRESSED != 0
}

#[cfg(test)]
mod redaction_tests {
    use super::{PASSWORD_AT, PASSWORD_LEN, PASSWORD_MARKER, redacted, redacted_login};

    fn login(kind: u8, len: usize) -> Vec<u8> {
        let mut p = vec![0u8; len];
        p[0] = kind;
        p[PASSWORD_AT..PASSWORD_AT + PASSWORD_LEN]
            .copy_from_slice(b"hunter2hunter2hunter2hunter2hunt");
        p
    }

    #[test]
    fn a_recorded_login_does_not_carry_the_password() {
        // Both forms: the 101-byte VIE 0x09 and the 165-byte Continuum 0x24.
        for (kind, len) in [(0x09u8, 101usize), (0x24, 165)] {
            let raw = login(kind, len);
            let safe = redacted_login(&raw).expect("a login should be redacted");
            assert_eq!(safe.len(), raw.len(), "length must not shift");
            assert_eq!(
                &safe[PASSWORD_AT..PASSWORD_AT + PASSWORD_LEN],
                PASSWORD_MARKER
            );
            assert!(
                !safe.windows(7).any(|w| w == b"hunter2"),
                "the password survived in a {kind:#04x} login"
            );
            // Everything outside the field is untouched, so the replay is unchanged.
            assert_eq!(safe[..PASSWORD_AT], raw[..PASSWORD_AT]);
            assert_eq!(
                safe[PASSWORD_AT + PASSWORD_LEN..],
                raw[PASSWORD_AT + PASSWORD_LEN..]
            );
        }
    }

    #[test]
    fn other_packets_are_recorded_untouched() {
        // Not a login: left alone, so nothing else in the recording changes.
        let mut position = vec![0u8; 101];
        position[0] = 0x03;
        assert!(redacted_login(&position).is_none());
        // A login too short to hold the field is left alone rather than panicking;
        // the data comes off the network and may be anything.
        assert!(redacted_login(&[0x24, 0x00, 0x01]).is_none());
        assert!(redacted_login(&[]).is_none());
        assert!(redacted(&position).is_none());
        assert!(redacted(&[0x06]).is_none());
        assert!(redacted(&[0x17, 0x00, 0x01]).is_none());
        assert!(redacted(&[]).is_none());
    }

    /// A chat packet of `chat_type` with `text`.
    fn chat(chat_type: u8, text: &str) -> Vec<u8> {
        let mut p = vec![0x06, chat_type, 0, 0xff, 0xff];
        p.extend_from_slice(text.as_bytes());
        p.push(0);
        p
    }

    /// The text of a recorded chat packet.
    fn text(p: &[u8]) -> String {
        let t = &p[5..];
        String::from_utf8_lossy(&t[..t.iter().position(|&b| b == 0).unwrap()]).into_owned()
    }

    #[test]
    fn a_recorded_chat_command_does_not_carry_its_password() {
        let cases = [
            (2u8, "?password=Invented12", "?password"),
            (2, "?PASSWORD=Invented12", "?PASSWORD"),
            (2, "*passwd Invented12", "*passwd"),
            (2, "?local_password Invented12", "?local_password"),
            (2, "?squadcreate=Squad:Invented12", "?squadcreate"),
            (2, "?squadjoin=Squad:Invented12", "?squadjoin"),
            (3, "?squadpassword=Invented12", "?squadpassword"),
            (5, "?grplogin mod Invented12", "?grplogin"),
            (
                7,
                ":Someone:?squadjoin=Squad:Invented12",
                ":Someone:?squadjoin",
            ),
        ];
        for (kind, typed, kept) in cases {
            let raw = chat(kind, typed);
            let safe = redacted(&raw).unwrap_or_else(|| panic!("{typed:?} was recorded as typed"));
            assert!(
                !safe.windows(10).any(|w| w == b"Invented12"),
                "{typed:?}: the password survived"
            );
            assert_eq!(text(&safe), format!("{kept} [redacted on recording]"));
            assert_eq!(safe[..5], raw[..5], "{typed:?}: the header is kept");
        }
    }

    #[test]
    fn other_chat_is_recorded_untouched() {
        for (kind, typed) in [
            (2u8, "my password is not here"),
            (2, "?go duel"),
            (2, "?passwords"),
            (2, "?password"),
            (2, "password=x"),
            (2, ":Someone:?password=x"),
            (7, "Someone:?password=x"),
            (7, ":Someone:hello"),
        ] {
            assert!(redacted(&chat(kind, typed)).is_none(), "{typed:?}");
        }
    }

    /// What the recorder writes reaches the file redacted, every kind of it.
    #[test]
    fn the_recorder_writes_no_password_or_form() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let mut rec = super::Recorder::new(Box::new(sink.clone()), 0, &[]).unwrap();
        let mut login = login(0x09, 101);
        login[PASSWORD_AT..PASSWORD_AT + 10].copy_from_slice(b"Invented12");
        let mut form = vec![0u8; 766];
        form[0] = 0x17;
        form[1..11].copy_from_slice(b"Invented12");
        for p in [login, chat(2, "?password=Invented12"), form] {
            rec.client_packet(1, &p);
        }
        drop(rec);
        let bytes = sink.0.lock().unwrap().clone();
        assert!(!bytes.windows(10).any(|w| w == b"Invented12"));
        let player = super::Player::from_bytes(&bytes).unwrap();
        assert_eq!(player.replay.records.len(), 3, "each is still recorded");
    }

    #[test]
    fn a_recorded_registration_form_carries_nothing_of_the_player() {
        let mut form = vec![0u8; 766];
        form[0] = 0x17;
        form[1..15].copy_from_slice(b"Invented Namer");
        form[33..54].copy_from_slice(b"someone@invented.test");
        form[700..709].copy_from_slice(b"Invented9");
        let safe = redacted(&form).expect("the form should be redacted");
        assert_eq!(safe.len(), form.len(), "length must not shift");
        assert_eq!(safe[0], 0x17);
        assert!(safe[1..].starts_with(b"[form redacted on recording]"));
        assert!(safe[29..].iter().all(|&b| b == 0), "nothing else is left");
    }
}

#[cfg(test)]
mod flush_tests {
    /// A session flushes after every send; the recording goes out to the file
    /// once a second of that, not every time.
    #[test]
    fn the_recording_is_flushed_once_a_second() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Flushes(Arc<Mutex<usize>>);
        impl Write for Flushes {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                *self.0.lock().unwrap() += 1;
                Ok(())
            }
        }
        let sink = Flushes::default();
        let mut r = super::Recorder::new(Box::new(sink.clone()), 500, &[]).unwrap();
        for now in (500..=5_500).step_by(10) {
            r.flush_now_and_then(now);
        }
        assert_eq!(
            *sink.0.lock().unwrap(),
            5,
            "at 1.5, 2.5, 3.5, 4.5 and 5.5 s"
        );
        drop(r);
        assert_eq!(*sink.0.lock().unwrap(), 6, "and once more as it ends");
    }
}
