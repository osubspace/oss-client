//! A client-side SubSpace game session: the protocol layer between the transport
//! (`oss-net`) and a game (the graphical client or a headless bot).
//!
//! It is sans-IO like `oss-net`: feed it datagrams and the time, poll it for datagrams
//! to send and for [`SessionEvent`]s. [`udp::UdpDriver`] connects it to a real socket.
//!
//! The session logs in, enters an arena, keeps the arena settings and player list,
//! fetches the map (or accepts one from a cache), answers security checks and sends
//! your position. Packet handling follows ASSS (server truth) and the nullspace and
//! mervbot clients.

pub mod client;
pub mod directory;
pub mod lookup;
pub mod machine;
pub mod map;
pub mod replay;
pub mod security;
pub mod sim;
pub mod test_zone;
pub mod udp;

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use oss_net::{
    CipherKind, Config, Connection, DisconnectReason, Era, Event as NetEvent, Handshake,
    VieClientHandshake,
};
use oss_proto::c2s::{
    self, GoArena, Login, MapRequest, Registration, SecurityResponse, SetFreq, SetShip,
};
use oss_proto::s2c::ChatBody;
use oss_proto::s2c::{self, MapFilename, login_code};
use oss_proto::wire::Redacted;
use oss_proto::{C2SPosition, ClientSettings, FixedStr, Packet, S2CPacket, WeaponInfo, checksum};

pub use client::{ClientProfile, LoginForm, Profile, SecurityAnswer, SecurityChallenge, VieClient};
pub use oss_net::DisconnectReason as Reason;
pub use oss_proto::common::chat_type;
pub use oss_proto::common::{Brick, ObjectChange, object_change};
pub use oss_proto::s2c::BallPosition;

/// Spectator "ship".
pub const SPECTATOR: u8 = 8;

/// The longest player name, in characters.
///
/// SubSpace 1.34's name box stops at 23, and the biller's login reply has
/// room for 23 and a terminator. Anything that takes a name refuses a longer
/// one rather than cutting it: a cut name is a different account.
pub const MAX_NAME: usize = 23;

/// Why SubSpace 1.34's own name box refuses `name`, in its words, or `None`
/// if it does not.
///
/// It refuses a name that starts with a symbol, and a name with a colon
/// anywhere in it: `:name:` is how a remote private message is addressed,
/// so a name with a colon could not be sent one. The length is
/// [`MAX_NAME`]'s to check.
pub fn name_refusal(name: &str) -> Option<&'static str> {
    if name
        .chars()
        .next()
        .is_some_and(|c| !c.is_ascii_alphanumeric())
    {
        return Some("Player name cannot start with a symbol.");
    }
    if name.contains(':') {
        return Some("Player name cannot contain a colon.");
    }
    None
}

/// Whether `password` may go in a login: not empty, not beginning with NUL
/// (empty to a zone, which reads the field up to its first NUL), and not
/// nothing but spaces. A zone counts an empty password as a wrong try
/// towards its lock-out, and the original clients send none: SubSpace 1.34
/// says "You must specify a password." and Continuum's Play will not close
/// its password box while it is empty. A box of spaces is that, typed by
/// accident -- Space pressed meaning the Remember line, say. The form's Play
/// and the command line ask this; the session itself refuses only what is
/// empty to a zone, and sends a password of spaces as the original does.
pub fn password_is_sendable(password: &str) -> bool {
    !password.is_empty() && !password.starts_with('\0') && !password.chars().all(|c| c == ' ')
}

/// Which of the form's two round buttons for sex the player chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sex {
    Male,
    Female,
}

impl Sex {
    /// The byte C2S `0x17` carries: `M` or `F`.
    pub fn byte(self) -> u8 {
        match self {
            Sex::Male => b'M',
            Sex::Female => b'F',
        }
    }
}

/// What the player put into a zone's registration form, for
/// [`Session::send_registration`]: the questions SubSpace and Continuum ask.
///
/// Only the e-mail is required, as Continuum requires only that; everything
/// else may be left as not given. Text is trimmed as it is sent, in
/// Windows-1252, and cut to fit the packet's fields with a NUL after it. An age of 0 is "not given", and so is a sex of
/// `None`, which is sent as a 0 byte rather than as either letter, so the zone
/// is not told an answer the player never gave. There is deliberately no field for the machine
/// description the original clients added: nothing about the computer is sent.
///
/// `Debug` is written out rather than derived so a log line cannot print what
/// the player typed.
#[derive(Clone, PartialEq, Eq)]
pub struct RegistrationForm {
    pub real_name: String,
    pub email: String,
    pub city: String,
    /// "State/Country" on the form.
    pub state: String,
    pub age: u8,
    pub from_home: bool,
    pub from_work: bool,
    pub from_school: bool,
    /// `None` when neither round button was chosen.
    pub sex: Option<Sex>,
}

impl fmt::Debug for RegistrationForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistrationForm").finish_non_exhaustive()
    }
}

/// The registration packet for `form`. Its text goes as the original clients
/// send it: one Windows-1252 byte a character ([`windows_1252`]), each field at
/// most its length less one, then NUL, so a zone reading it as a C string reads
/// what was sent. A character Windows-1252 has no byte for goes as `?`, as
/// Windows itself sends one it cannot convert.
fn registration_packet(form: &RegistrationForm) -> Registration {
    fn field<const N: usize>(text: &str) -> FixedStr<N> {
        let bytes: Vec<u8> = text
            .trim()
            .chars()
            .map(|c| windows_1252::byte(c).unwrap_or(b'?'))
            .take_while(|&b| b != 0)
            .take(N - 1)
            .collect();
        FixedStr::new(&bytes)
    }
    Registration {
        real_name: field(&form.real_name),
        email: field(&form.email),
        city: field(&form.city),
        state: field(&form.state),
        sex: form.sex.map_or(0, Sex::byte),
        age: form.age,
        from_home: u8::from(form.from_home),
        from_work: u8::from(form.from_work),
        from_school: u8::from(form.from_school),
        ..Default::default()
    }
}

/// The four login fields, from offset 73 to the redirect id, that the two
/// login forms fill differently.
struct LoginTail {
    /// Offset 73.
    unknown1: u16,
    /// Offset 81: the address the socket is bound to in the Continuum form,
    /// the constant 555 in the SubSpace form.
    bound_ip: u32,
    /// Offset 89.
    server_ip: u32,
    /// Offset 93.
    bound_port: u16,
}

impl LoginTail {
    /// The SubSpace form, as the SubSpace 1.34 client fills it.
    ///
    /// Read from the 1.34 client's own login code, which zeroes all 101 bytes
    /// and then writes, after the password: the machine id, a connection type
    /// (4 unless a dial-up connection is open), the timezone bias, the word
    /// below at 73, the version 134, the constants 444 at 77 and 555 at 81,
    /// and at 85 a random number it chose once at install and keeps in the
    /// registry. It writes nothing from 89 on: no zone address and no port.
    /// Four logins by that client, recorded and decrypted on 2026-11-14,
    /// carry exactly these values. (The redirect id at 95 is the session's
    /// own. It is zero unless this client followed a redirect, and the 1.34
    /// client follows none.)
    ///
    /// **Two more things that client can do are not copied.** It reports
    /// another connection type than 4 while a dial-up connection is open. And
    /// it writes zero in place of 444 and 555 if its start-up never finished
    /// loading its files, in which case it does not get as far as a login.
    ///
    /// **Offset 73 is the machine id folded to a word.** The client computes
    /// it once at start-up and ORs in any bit in which the machine id differs
    /// from the copy it stored at its last successful login, so on a computer
    /// whose drive has not changed it is this fold alone.
    ///
    /// **Offset 85 stays zero here.** This client keeps no install number, a
    /// zone cannot tell a chosen-at-random number from another, and zero is
    /// what the Continuum form carries there.
    fn subspace(machine_id: u32) -> Self {
        Self {
            unknown1: (machine_id ^ (machine_id >> 8) ^ (machine_id >> 16)) as u16,
            bound_ip: 555,
            server_ip: 0,
            bound_port: 0,
        }
    }
}

/// Text as the original clients put it on the wire: Windows-1252, one byte a
/// character.
///
/// **Windows-1252 on every system, deliberately.** The original Continuum
/// client sends the Windows system code page, so it and this client agree only
/// on Western-European Windows; a player on, say, Cyrillic Windows with a
/// non-Latin name would see the two differ. One fixed code page means one
/// account behaves the same on every machine this client runs on, and it is
/// what a zone's billing server sees from nearly every player on SSC.
pub mod windows_1252 {
    /// The byte for `c`, where Windows-1252 has one.
    pub fn byte(c: char) -> Option<u8> {
        let u = u32::from(c);
        match u {
            0x00..=0x7F | 0xA0..=0xFF => u8::try_from(u).ok(),
            _ => Some(match c {
                '\u{20AC}' => 0x80,
                '\u{201A}' => 0x82,
                '\u{0192}' => 0x83,
                '\u{201E}' => 0x84,
                '\u{2026}' => 0x85,
                '\u{2020}' => 0x86,
                '\u{2021}' => 0x87,
                '\u{02C6}' => 0x88,
                '\u{2030}' => 0x89,
                '\u{0160}' => 0x8A,
                '\u{2039}' => 0x8B,
                '\u{0152}' => 0x8C,
                '\u{017D}' => 0x8E,
                '\u{2018}' => 0x91,
                '\u{2019}' => 0x92,
                '\u{201C}' => 0x93,
                '\u{201D}' => 0x94,
                '\u{2022}' => 0x95,
                '\u{2013}' => 0x96,
                '\u{2014}' => 0x97,
                '\u{02DC}' => 0x98,
                '\u{2122}' => 0x99,
                '\u{0161}' => 0x9A,
                '\u{203A}' => 0x9B,
                '\u{0153}' => 0x9C,
                '\u{017E}' => 0x9E,
                '\u{0178}' => 0x9F,
                _ => return None,
            }),
        }
    }

    /// `text` in Windows-1252, or the first character it has no byte for.
    pub fn encode(text: &str) -> Result<Vec<u8>, char> {
        text.chars().map(|c| byte(c).ok_or(c)).collect()
    }
}

/// Who to log in as and where to go.
///
/// `Debug` is written out rather than derived so the password cannot be printed.
/// See the impl below.
#[derive(Clone)]
pub struct SessionConfig {
    pub name: String,
    pub password: String,
    /// Arena to enter; `None` for any public arena. A number is that public
    /// arena, as `?go` reads one.
    pub arena: Option<String>,
    /// Ship to enter in: 0..=7, or [`SPECTATOR`].
    pub ship: u8,
    /// Screen size reported to the server (affects what it sends you).
    pub resolution: (u16, u16),
    /// The machine id the login carries. The default is this computer's, the
    /// way the original SubSpace client chooses it ([`machine::machine_id`]);
    /// zones ban and link aliases by it, so it must not be one value shared by
    /// every copy. A program running many sessions at once, such as a bot
    /// swarm, gives each its own.
    pub machine_id: u32,
    /// UTC minus local time, in minutes, as Windows keeps it: 0 in London, 300
    /// in New York. The default is this computer's standard bias
    /// ([`machine::timezone_bias`]).
    pub timezone_bias: i16,
    /// Set the arena-entry packet's optional-graphics byte: *"send me every LVZ
    /// file, including the ones this arena marks optional"*. Bots usually don't
    /// need any of them.
    ///
    /// **It does two different jobs depending on what kind of client the server
    /// thinks you are, and the difference is worth knowing before changing it.**
    /// ASSS decides what to list in `core/mapnewsdl.c`:
    ///
    /// ```text
    /// if (p->type == T_CONT || p->flags.want_all_lvz)    /* line 137 */
    ///     for each file: if (!data->optional || p->flags.want_all_lvz)  /* 145 */
    /// else
    ///     /* the map, and nothing else */
    /// ```
    ///
    /// `want_all_lvz` is this byte (`core/arenaman.c:599`), and `T_CONT` means the
    /// session negotiated Continuum's own cipher — which this repository does not
    /// implement, so a client built from here is `T_VIE`. So:
    ///
    /// - **A Continuum-capable build with this set** is listed the arena's files
    ///   *including the optional ones*, which Continuum itself is never offered.
    ///   That is strictly more downloading than the real client does, and
    ///   clearing the byte is what makes it match.
    /// - **A build from this repository with this set** is listed the same
    ///   everything. Clearing the byte leaves it the map and no graphics at all,
    ///   because the byte is the only way a non-Continuum client is offered any.
    ///
    /// A zone marks a file optional by prefixing it with `+` in its arena
    /// settings (`General:LevelFiles`, read in `core/mapdata.c:521`);
    /// `SubspaceServer.NET` does the same thing in
    /// `Modules/MapNewsDownload.cs:155,161`. Both read on 2026-11-17.
    pub want_lvz: bool,
    /// Say yes, without asking, when the zone offers to create the name.
    ///
    /// A zone that does not know a name answers the login with
    /// [`login_code::NEW_USER`]. The real clients then ask the player and, on a
    /// yes, send the same login again on the same connection with the packet's
    /// "new user" byte set (mervbot `generatePassword`, `clientprot.cpp`). This
    /// session does the same: the first login always goes out with the byte
    /// clear, the offer arrives as [`SessionEvent::NewUserRequired`], and
    /// [`Session::create_account`] is the yes. With this set, the session gives
    /// that yes itself, which is what a script or a bot wants.
    ///
    /// So this can never create an account the zone did not first say was new.
    /// Subgame's accounts do not survive a zone restart, so against a freshly
    /// started subgame **every** name is new and every login takes the extra
    /// round trip. ASSS reads the byte only on the billing path (`billing_ssc.c`
    /// forwards it as `MakeNew`); a billerless ASSS zone takes any name either way.
    pub new_user: bool,
    /// Which client to present as on the wire: the login form and the answer to a
    /// security challenge. Defaults to [`VieClient`].
    ///
    /// A Continuum cipher needs the Continuum forms with it — an ASSS zone picks
    /// which it expects from the encryption, not from the packet's type byte, and
    /// drops a mismatched login without saying so. See [`mod@client`].
    pub client: Profile,
    /// The login id a redirect handed over ([`SessionEvent::Redirected`]),
    /// carried in the login packet to the zone it pointed at. Zero for an
    /// ordinary login, and zero in every redirect seen so far: both servers
    /// whose source we have always send it as zero.
    pub redirect_id: u32,
}

/// Everything but the password, which prints as `<redacted>`.
///
/// This is the config handed to a [`Session`], so it is the likeliest of all of
/// them to be logged while someone is working out why a connection failed. Redacted
/// at the field rather than on the type: every other field is worth reading, and a
/// type that prints nothing is a type nobody can debug.
impl fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionConfig")
            .field("name", &self.name)
            .field("password", &Redacted)
            .field("arena", &self.arena)
            .field("ship", &self.ship)
            .field("resolution", &self.resolution)
            .field("machine_id", &self.machine_id)
            .field("timezone_bias", &self.timezone_bias)
            .field("want_lvz", &self.want_lvz)
            .field("new_user", &self.new_user)
            .field("client", &self.client)
            .field("redirect_id", &self.redirect_id)
            .finish()
    }
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            name: "oss-player".into(),
            password: String::new(),
            arena: None,
            ship: SPECTATOR,
            resolution: (1920, 1080),
            machine_id: machine::machine_id(None),
            timezone_bias: machine::timezone_bias(),
            want_lvz: false,
            new_user: false,
            client: client::vie(),
            redirect_id: 0,
        }
    }
}

/// Where the session is in the login sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Connecting,
    LoggingIn,
    EnteringArena,
    /// Waiting for the map (from the cache or the server).
    WaitingForMap,
    Playing,
    Closed,
}

/// A player in the arena (including you).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Player {
    pub pid: i16,
    pub name: String,
    pub squad: String,
    /// 0..=7, or [`SPECTATOR`].
    pub ship: u8,
    pub freq: i16,
    pub kill_points: i32,
    pub flag_points: i32,
    pub wins: i16,
    pub losses: i16,
    /// Flags carried.
    pub flags: i16,
    /// The host this player rides as a turret, or -1, as far as the zone has said.
    /// The zone says nothing when a death, or a change of ship or freq, ends a
    /// ride, so those end it here too. Your own is not to be trusted: not every
    /// zone tells you of it.
    pub attached_to: i16,
    /// Last position received (pixels, pixels/10 s), if any.
    pub position: Option<RemotePosition>,
}

/// A position update for another player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RemotePosition {
    pub x: i16,
    pub y: i16,
    pub x_speed: i16,
    pub y_speed: i16,
    /// 0..40.
    pub rotation: u8,
    /// [`oss_proto::position::status`] bits.
    pub status: u8,
    pub bounty: u16,
    /// Energy, when the server sends it.
    pub energy: Option<u16>,
    /// Server time of the update (low 16 bits for small packets, extended).
    pub server_ticks: u32,
    /// How old the report already was when the server stamped it: the sender's
    /// upload time in ticks, as the server measured it (`server_ticks` minus the
    /// sender's own stamp). The original clients carry a remote ship forward by
    /// this plus their own `now - server_ticks`.
    pub c2s_latency: u8,
    /// A weapon fired with this update.
    pub weapon: Option<WeaponInfo>,
}

/// Your own ship, as reported to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OwnPosition {
    /// Pixels.
    pub x: i16,
    pub y: i16,
    /// Pixels per 10 seconds.
    pub x_speed: i16,
    pub y_speed: i16,
    /// 0..40.
    pub rotation: u8,
    pub status: u8,
    pub bounty: u16,
    pub energy: i16,
    pub weapon: WeaponInfo,
    /// Dead/respawning: the server is told you are nowhere.
    pub dead: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    /// The transport handshake finished; logging in.
    Connected,
    /// The login was not sent: the name or the password has a character no
    /// zone can receive (one with no Windows-1252 byte), and sending anything
    /// else in its place would be a login the player did not make. The
    /// connection is closed. `message` says which, and never the character.
    LoginNotSent {
        message: &'static str,
    },
    /// The zone does not know this name and offers to create it
    /// ([`login_code::NEW_USER`]). The connection is still open: answer with
    /// [`Session::create_account`], or [`Session::disconnect`] to decline.
    ///
    /// `name` is the name the zone does not know. Continuum asks only "Unknown
    /// name. Would you like to create a new user...?", and the graphical
    /// client asks the same; the name is here for a caller that wants to say
    /// more, as `oss-bot` does in its log.
    NewUserRequired {
        name: String,
        /// The zone's own words, when it sent some (S2C `0x33`).
        zone_text: Option<String>,
    },
    /// The zone let the player in and asks for its registration form (the login
    /// reply's demographics byte). The session waits, short of the arena, until
    /// [`Session::send_registration`], [`Session::skip_registration`] or
    /// [`Session::disconnect`]. The graphical client offers a player only the
    /// first and the last, as Continuum does; skipping is for a bot, which has
    /// nobody to ask.
    RegistrationWanted,
    /// The zone refused the login.
    LoginFailed {
        code: u8,
        /// What the code means, in a sentence for the player, with what to do
        /// about it.
        message: &'static str,
        /// The zone's own words, when it sent some (S2C `0x33`, just before the
        /// refusal). They are what the player should read: a zone that locks a
        /// name out after too many wrong passwords says so, and for how long,
        /// while the code it refuses with only says "busy".
        zone_text: Option<String>,
    },
    LoggedIn,
    /// Your player id in the arena.
    ///
    /// **A deliberate divergence in pace.** Measured against Trench Wars on
    /// 2026-11-12, a real Continuum client took about eight seconds between the
    /// login reply and entering the arena, where this one takes about 27
    /// milliseconds. The eight seconds were the news file and the settings
    /// arriving over a connection nobody has any more; nothing in the protocol
    /// asks for the wait, no zone met so far has objected to arriving quickly,
    /// and the news is still fetched -- [`Session::request_news_if_new`], on
    /// login, skipping it when the cached copy matches the zone's checksum,
    /// which is what Continuum does. So the gap is recorded rather than
    /// reproduced: if a zone is ever found that needs the pause, it belongs
    /// here, with that zone named.
    EnteredArena {
        pid: i16,
    },
    /// Arena settings (sent on entry and whenever they change).
    Settings(Box<ClientSettings>),
    /// The arena's map. Answer with [`Session::use_cached_map`] or
    /// [`Session::download_map`].
    MapNeeded {
        name: String,
        checksum: u32,
    },
    /// A sized transfer is partway through. Fires for the map, for every LVZ file
    /// and for anything else fetched this way -- it was called `MapProgress` and
    /// carried no name, so a client could only show a bare percentage that
    /// restarted at every file and looked like it was stuck in a loop.
    TransferProgress {
        /// What is being fetched, for a caller that wants to say so.
        name: String,
        received: usize,
        total: usize,
    },
    /// The arena's extra files (LVZ), listed after its map. Answer each with
    /// [`Session::use_cached_file`] or [`Session::download_file`].
    FilesListed(Vec<ArenaFile>),
    /// An extra file is ready (raw bytes) and its CRC is the one the zone
    /// listed. Cache it if it was downloaded.
    FileReady {
        name: String,
        data: Vec<u8>,
        downloaded: bool,
    },
    /// An extra file came down damaged twice (its CRC was not the one the zone
    /// listed), so it is left out: no [`SessionEvent::FileReady`] follows for it.
    /// The visit goes on, since the files are not part of any answer to the
    /// zone. `reason` says what was wrong with the last copy.
    FileRejected {
        name: String,
        reason: String,
    },
    /// The zone's news file, as text ([`Session::request_news`] asked for it).
    News(String),
    /// A flag is on the map at tile (x, y), owned by `freq` (`0xFFFF` neutral)
    /// (S2C `0x12`).
    FlagLocation {
        id: u16,
        x: u16,
        y: u16,
        freq: u16,
    },
    /// A player picked up (or, for turf flags, claimed) a flag (S2C `0x13`).
    FlagPickup {
        id: u16,
        pid: i16,
    },
    /// A player dropped every flag they carried (S2C `0x16`).
    FlagsDropped {
        pid: i16,
    },
    /// A team won the flag game (S2C `0x14`).
    FlagVictory {
        freq: i16,
        points: i32,
    },
    /// Owner of every static (turf) flag, by flag id; -1 = none (S2C `0x22`).
    TurfFlags(Vec<i16>),
    /// Periodic flag reward: (freq, points per player) (S2C `0x23`).
    FlagReward(Vec<(i16, i16)>),
    /// The speed game ended and its results came (S2C `0x24`).
    SpeedGameOver,
    /// A ball's position, carrier or shooter (S2C `0x2E`).
    Ball(BallPosition),
    /// A team scored a goal (S2C `0x0B`).
    Goal {
        freq: i16,
        points: i32,
    },
    /// `pid` attached to `host` as a turret, or detached (`host` -1) (S2C `0x0E`).
    Attached {
        pid: i16,
        host: i16,
    },
    /// The zone took `pid`, who is you or a replay's recorder, off the host it
    /// rides (S2C `0x0E` naming nobody).
    TakenOffHost {
        pid: i16,
    },
    /// Everyone attached to `pid` was detached (S2C `0x15`).
    TurretsDetached {
        pid: i16,
    },
    /// Bricks placed (S2C `0x21`); an empty list clears them all.
    Bricks(Vec<Brick>),
    /// King of the hill: a crown given (`on`) or taken, for `pid` (-1 = everyone)
    /// (S2C `0x2C`).
    Crown {
        on: bool,
        ticks: u32,
        pid: i16,
    },
    /// Your crown timer set (`add` false) or extended (S2C `0x2B`/`0x2D`).
    CrownTimer {
        ticks: u32,
        add: bool,
    },
    /// LVZ objects shown (`true`) or hidden (S2C `0x35`).
    ObjectsToggled(Vec<(u16, bool)>),
    /// LVZ object properties changed (S2C `0x36`).
    ObjectsChanged(Vec<ObjectChange>),
    /// The map is ready (decompressed `.lvl` bytes) and its CRC is the one the
    /// zone announced. Cache it if it was downloaded.
    MapReady {
        name: String,
        data: Vec<u8>,
        downloaded: bool,
    },
    /// The map cannot be used: it came down damaged twice (its CRC was not the
    /// one the zone announced, or it would not decompress), or it has the zone's
    /// CRC but does not read as a map. The session has hung up rather than
    /// answer the zone's security checks with a map known to be wrong; a
    /// [`SessionEvent::Closed`] follows. `reason` finishes a sentence that
    /// starts with the map's name -- "arrived damaged twice (...)", "has the
    /// zone's checksum but does not read as a map (...)" -- for the log and
    /// for the player.
    MapRejected {
        name: String,
        reason: String,
    },
    /// The arena entry sequence finished; positions can flow.
    Playing,
    PlayerEntered(i16),
    PlayerLeft(i16),
    /// A player's position report was taken, carried with the event: two can be
    /// taken for one player before events are read (a shot, then a batched entry
    /// moments later), and the player's position by then is only the last of
    /// them.
    PlayerMoved(i16, RemotePosition),
    /// A shot in a position report that was not taken (older than the last one,
    /// or stamped implausibly far ahead): it is fired from where the report says,
    /// and the ship stays where it is. The original client fires every weapon it
    /// is sent, whatever the order (nullspace `WeaponManager::OnWeaponPacket`,
    /// MIT); dropping the report whole lost the shot.
    PlayerShot(i16, RemotePosition),
    ShipChanged {
        pid: i16,
        ship: u8,
        freq: i16,
    },
    FreqChanged {
        pid: i16,
        freq: i16,
    },
    Kill {
        killer: i16,
        killed: i16,
        bounty: i16,
        green: u8,
    },
    Chat {
        kind: u8,
        pid: i16,
        name: Option<String>,
        text: String,
        sound: u8,
    },
    /// Seeds for greens and doors (S2C `0x18`).
    Seeds {
        green_seed: u32,
        door_seed: u32,
        timestamp: u32,
    },
    /// The server asked for a warp to (x, y) tiles.
    WarpTo {
        x: i16,
        y: i16,
    },
    /// The server reset your ship (respawn with initial loadout).
    ShipReset,
    /// Another player picked up the green on tile (x, y) (S2C `0x08`).
    GreenTaken {
        pid: i16,
        x: i16,
        y: i16,
        prize: i16,
    },
    /// A prize from the server: `count` copies of `prize` (negative = bad).
    PrizeReceived {
        count: i16,
        prize: i16,
    },
    Closed(DisconnectReason),
    /// The zone sent something a security answer is built from in a form the
    /// session cannot read -- its arena settings or its map announcement -- and
    /// neither can be asked for again, so the session has hung up rather than
    /// answer with checksums known to be wrong. A [`SessionEvent::Closed`]
    /// follows. `reason` is a sentence for the player.
    Refused {
        reason: String,
    },
    /// The zone sent the player on to another zone (S2C `0x3B`), and this
    /// session has hung up on the first. Connect to `server` with the same name
    /// and password, put `login_id` in [`SessionConfig::redirect_id`], and enter
    /// `arena` (`None`: any public arena).
    ///
    /// Some zones in the live list are only this: the zone takes the login and
    /// answers the arena request with a redirect to where the game really is.
    /// A client that ignores it waits for an arena that never comes.
    Redirected {
        /// `a.b.c.d:port`.
        server: String,
        arena: Option<String>,
        login_id: u32,
    },
    /// The zone's arenas, in the order it sent them, as (name, players, whether
    /// it is the arena you are in) (S2C `0x2F`). Zones send it in answer to
    /// `?arena`; the wire marks your own arena by sending its count negated.
    ArenaList(Vec<ArenaListed>),
    /// Any packet the session doesn't interpret itself.
    Other(Box<S2CPacket>),
}

/// One arena on the list a zone sends in answer to `?arena`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArenaListed {
    pub name: String,
    /// How many players are in it.
    pub players: u16,
    /// The arena you are in. Continuum shows it first, marked `>`.
    pub yours: bool,
}

/// The map the arena uses.
/// A file the arena lists after its map (an LVZ).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArenaFile {
    /// Index for the file request (1 = first file after the map).
    pub index: u16,
    pub name: String,
    /// CRC-32 of the file.
    pub checksum: u32,
    pub size: u32,
}

#[derive(Debug, Clone)]
struct MapInfo {
    name: String,
    checksum: u32,
    /// Row-major 1024×1024 tiles, for the security map checksum, with large
    /// objects expanded over their area. Set only from a map whose CRC matched
    /// `checksum` and which read as a map.
    tiles: Option<Vec<u8>>,
    /// [`checksum::map_crc32`] of `tiles`, worked out once when they are set:
    /// it depends on the map alone, and is a read of a million tiles that every
    /// security check used to repeat.
    tiles_crc32: Option<u32>,
    /// Downloads of this map that arrived damaged (a checksum that is not the
    /// zone's, or data that would not decompress).
    bad_downloads: u8,
}

/// How many damaged copies of the map a session takes before it gives up: the
/// first is asked for again, the second ends the visit
/// ([`SessionEvent::MapRejected`]).
const MAX_BAD_MAP_DOWNLOADS: u8 = 2;

/// The same for each extra file: the first damaged copy is asked for again, the
/// second leaves the file out ([`SessionEvent::FileRejected`]).
const MAX_BAD_FILE_DOWNLOADS: u8 = 2;

pub struct Session {
    /// The code the zone let the login in with, once it has.
    admitted_with: Option<u8>,
    conn: Connection,
    cfg: SessionConfig,
    /// The zone's address and our own bound port, for the Continuum-form
    /// login's tail.
    /// `(0, 0)` until a driver supplies them; see
    /// [`Session::set_local_endpoint`].
    endpoint: (u32, u16),
    state: State,
    pid: Option<i16>,
    players: BTreeMap<i16, Player>,
    /// Each player's last position report taken, for the stamp tests. Kept across
    /// a ship change, where the player's own position is cleared: a report sent
    /// before the change, arriving after it, is still out of order.
    last_report: BTreeMap<i16, RemotePosition>,
    settings: Option<Box<ClientSettings>>,
    settings_raw: Vec<u8>,
    map: Option<MapInfo>,
    /// Extra files listed with the map.
    files: Vec<ArenaFile>,
    /// Indices of listed files already accepted (downloaded with the right CRC,
    /// or taken from a cache that matched). A repeat of one changes nothing.
    files_accepted: std::collections::BTreeSet<u16>,
    /// Damaged copies received so far, by file index.
    files_bad: BTreeMap<u16, u8>,
    /// Flag ids the server reported as turf (static) flags.
    turf_flags: std::collections::BTreeSet<u16>,
    /// File requests waiting for the current transfer to finish (0 = the map).
    downloads: VecDeque<u16>,
    /// A map or file transfer is in flight.
    downloading: Option<u16>,
    /// CRC-32 of the zone's news file from the login reply (0 = the zone has none).
    news_checksum: u32,
    /// The zone's own words about the login (S2C `0x33`), held until its answer
    /// arrives so they go out with it.
    login_text: Option<String>,
    /// A news request is in flight (the reply is an S2C `0x10` with no name).
    news_pending: bool,
    entering_done: bool,
    events: VecDeque<SessionEvent>,
    weapons_received: u32,
    last_position_ticks: Option<u32>,
    /// Your ship flashed (warp, respawn, uncloak) and no position packet has
    /// carried the flash bit yet. See [`Session::flash`].
    flash_pending: bool,
    /// A security check waiting for the map to load (its checksum is part of the
    /// answer).
    pending_security: Option<u32>,
    last_now_ms: u64,
    buf: Vec<u8>,
    /// Records the session to a replay file.
    recorder: Option<replay::Recorder>,
    /// Playing a replay back: no network, the clock comes from the recording.
    playback: bool,
    /// Playback clock: (session time, server ticks then).
    replay_clock: Option<(u64, u32)>,
    /// When the server last sent anything (session ms).
    last_data_ms: u64,
    /// The login on the wire carries the "new user" byte. Set once, by
    /// [`Session::create_account`]; a second [`login_code::NEW_USER`] after it is
    /// a refusal, so a zone that keeps answering it cannot loop us.
    new_user_sent: bool,
    /// [`SessionEvent::NewUserRequired`] is waiting for an answer.
    awaiting_new_user: bool,
    /// [`SessionEvent::RegistrationWanted`] is waiting for an answer.
    awaiting_registration: bool,
    /// Which security mechanism the connection uses, when the session was
    /// opened with [`Session::with_negotiation`].
    mechanism: Option<security::MechanismInUse>,
}

impl Session {
    /// A session using VIE encryption (what SubSpace servers expect).
    pub fn new(cfg: SessionConfig, now_ms: u64, seed: u32) -> Self {
        Self::with_handshake(cfg, now_ms, Box::new(VieClientHandshake::new(seed)))
    }

    /// Tell the session what address it is dialling and which local port it is
    /// dialling from, so the login can carry them.
    ///
    /// **Only the Continuum-form login carries them.** The SubSpace form
    /// leaves both at zero, as the SubSpace 1.34 client does (see
    /// `LoginTail::subspace`), whatever is set here.
    ///
    /// The Continuum form's tail reports both, and some servers read them: a zero
    /// server address together with a zero port is taken to mean a SOCKS5
    /// proxy, and the port is compared with the datagram's source port to
    /// detect NAT. **That is the Subspace Server .NET model, and it is the only
    /// one documented here, not the only one there is**: measured over six
    /// logins on 2026-11-12, a live zone enforced the address and the port
    /// *each independently* and rejected a zero address sent with a real port,
    /// which the conjunctive rule would have let through. Fill in both.
    /// Neither is knowable here — `oss_net` owns no socket — so
    /// whatever drives the socket supplies them. [`crate::udp::UdpDriver`] does it
    /// for you; a caller driving its own socket should call this before the
    /// session connects, and one that does not simply reports zeros, as it did
    /// before this existed.
    ///
    /// `server_ip` is the IPv4 address as a host-order `u32` (what
    /// `u32::from(Ipv4Addr)` gives); 0 for IPv6, which the field cannot carry.
    pub fn set_local_endpoint(&mut self, server_ip: u32, bound_port: u16) {
        self.endpoint = (server_ip, bound_port);
    }

    /// A session opened with a handshake built from the mechanism registry
    /// ([`security::client_handshake`]), which also says which mechanism the
    /// connection uses. The login form is then checked against the era that
    /// mechanism declares, so a mechanism from outside this repository is
    /// checked like the built-in ones.
    pub fn with_negotiation(
        cfg: SessionConfig,
        now_ms: u64,
        negotiation: security::Negotiation,
    ) -> Self {
        let mut session = Self::with_handshake(cfg, now_ms, negotiation.handshake);
        session.mechanism = Some(negotiation.mechanism);
        session
    }

    /// A session with any client handshake (e.g. unencrypted). Nothing says
    /// which mechanism it is, so the login form is checked against the kind of
    /// cipher it ends with; [`Session::with_negotiation`] is the way to open one
    /// from the mechanism registry.
    pub fn with_handshake(cfg: SessionConfig, now_ms: u64, handshake: Box<dyn Handshake>) -> Self {
        Self {
            conn: Connection::client(Config::client(), handshake, now_ms),
            cfg,
            endpoint: (0, 0),
            state: State::Connecting,
            pid: None,
            players: BTreeMap::new(),
            last_report: BTreeMap::new(),
            settings: None,
            settings_raw: Vec::new(),
            map: None,
            files: Vec::new(),
            files_accepted: Default::default(),
            files_bad: BTreeMap::new(),
            downloads: VecDeque::new(),
            turf_flags: Default::default(),
            downloading: None,
            news_checksum: 0,
            login_text: None,
            news_pending: false,
            entering_done: false,
            events: VecDeque::new(),
            weapons_received: 0,
            last_position_ticks: None,
            flash_pending: false,
            pending_security: None,
            last_now_ms: now_ms,
            buf: Vec::with_capacity(512),
            recorder: None,
            playback: false,
            replay_clock: None,
            last_data_ms: now_ms,
            new_user_sent: false,
            admitted_with: None,
            awaiting_new_user: false,
            awaiting_registration: false,
            mechanism: None,
        }
    }

    /// A session that plays a replay back: it sends nothing, and the records given to
    /// [`Session::feed`] drive it as packets from a server would.
    pub fn playback(cfg: SessionConfig, now_ms: u64) -> Self {
        let mut s = Self::new(cfg, now_ms, 0);
        s.playback = true;
        s.state = State::LoggingIn;
        s
    }

    pub fn is_playback(&self) -> bool {
        self.playback
    }

    /// Records everything from now on into `rec` (start before connecting to record
    /// a whole visit; a recording started later lacks what came before).
    pub fn record_to(&mut self, mut rec: replay::Recorder, now_ms: u64) {
        rec.meta(
            now_ms,
            "server_ticks",
            &self.server_ticks(now_ms).to_string(),
        );
        self.recorder = Some(rec);
    }

    /// Stops recording (the file is flushed and closed).
    pub fn stop_recording(&mut self) {
        self.recorder = None;
    }

    pub fn recording(&self) -> bool {
        self.recorder.as_ref().is_some_and(|r| !r.failed())
    }

    /// Adds a bookmark to the recording.
    pub fn mark(&mut self, now_ms: u64, text: &str) {
        if let Some(r) = self.recorder.as_mut() {
            r.marker(now_ms, text);
        }
    }

    /// Playback: applies one replay record at session time `now_ms`.
    ///
    /// Only a server packet counts as hearing from the server, so a recording
    /// shows the zone's silences as they were. The recorder's own positions
    /// come about ten times a second and used to count as well, which hid every
    /// silence: nothing that depends on one (`Flag:FlagBlankDelay`, for one)
    /// could be seen in a replay.
    pub fn feed(&mut self, now_ms: u64, rec: &oss_formats::replay::Record) {
        use oss_formats::replay::RecordKind;
        self.last_now_ms = now_ms;
        if rec.kind == RecordKind::ServerPacket {
            self.last_data_ms = now_ms;
        }
        match rec.kind {
            RecordKind::ServerPacket => self.handle_packet(now_ms, &rec.data),
            RecordKind::Meta => {
                if let Some(("server_ticks", v)) = rec.as_meta()
                    && let Ok(ticks) = v.parse::<u32>()
                {
                    self.replay_clock = Some((u64::from(rec.time_ms), ticks));
                }
            }
            // The recorder's own movement and shots, shown like anyone else's.
            RecordKind::ClientPacket => {
                let Ok(oss_proto::C2SPacket::Position(p)) = oss_proto::C2SPacket::decode(&rec.data)
                else {
                    return;
                };
                // Each one is stamped with the server's time as the client knew it
                // when it was sent, so the replay's clock follows them. The clock
                // noted when recording started is often from before the time sync
                // and far off, and a batched position's 10-bit stamp, unlike a
                // 16-bit one, is read wrongly from a clock that far off. Taken at
                // the record's own time: it may be fed a frame or more later.
                self.replay_clock = Some((u64::from(rec.time_ms), p.time));
                if let Some(pid) = self.pid {
                    self.update_position(
                        None,
                        pid,
                        RemotePosition {
                            x: p.x,
                            y: p.y,
                            x_speed: p.x_speed,
                            y_speed: p.y_speed,
                            rotation: (p.rotation as u8) % 40,
                            status: p.status,
                            bounty: p.bounty,
                            energy: Some(p.energy.max(0) as u16),
                            server_ticks: p.time,
                            c2s_latency: 0,
                            weapon: (p.weapon.kind() != 0).then_some(p.weapon),
                        },
                    );
                }
            }
            _ => {}
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn config(&self) -> &SessionConfig {
        &self.cfg
    }

    /// Your player id, once in an arena.
    pub fn pid(&self) -> Option<i16> {
        self.pid
    }

    pub fn me(&self) -> Option<&Player> {
        self.pid.and_then(|p| self.players.get(&p))
    }

    pub fn players(&self) -> impl Iterator<Item = &Player> {
        self.players.values()
    }

    pub fn player(&self, pid: i16) -> Option<&Player> {
        self.players.get(&pid)
    }

    pub fn settings(&self) -> Option<&ClientSettings> {
        self.settings.as_deref()
    }

    /// Server time in ticks (1/100 s), from the transport's clock sync (or, playing
    /// a replay, from the recording's clock).
    pub fn server_ticks(&self, now_ms: u64) -> u32 {
        match self.replay_clock {
            Some((base_ms, ticks)) => {
                ticks.wrapping_add((now_ms.saturating_sub(base_ms) / 10) as u32)
            }
            None => self.conn.server_ticks(now_ms),
        }
    }

    /// Milliseconds since the server last sent anything.
    pub fn ms_since_data(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_data_ms)
    }

    /// The connection's encryption ("opensec", "vie", ...) once connected.
    pub fn cipher_name(&self) -> Option<&'static str> {
        self.conn.cipher_name()
    }

    /// Which security mechanism the connection uses, when the session was
    /// opened with [`Session::with_negotiation`].
    pub fn mechanism(&self) -> Option<&security::MechanismInUse> {
        self.mechanism.as_ref()
    }

    /// What is wrong with sending `form` on this connection, if anything: the
    /// login form checked against the era of the connection's mechanism, or of
    /// its cipher's kind when the session does not know its mechanism.
    fn login_complaint(&self, form: &LoginForm) -> Option<&'static str> {
        login_form_mismatch(
            login_era(self.mechanism.as_ref(), self.conn.cipher_kind()),
            form.kind == c2s::kind::CONT_LOGIN,
        )
    }

    /// The server's OpenSec key, when it sent one.
    pub fn server_key(&self) -> Option<[u8; 32]> {
        self.conn.peer_key()
    }

    pub fn rtt_ms(&self) -> u64 {
        self.conn.rtt_ms()
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Feeds one received datagram.
    pub fn handle_datagram(&mut self, now_ms: u64, data: &[u8]) {
        self.last_now_ms = now_ms;
        self.last_data_ms = now_ms;
        self.conn.handle_datagram(now_ms, data);
        self.drain_net(now_ms);
    }

    /// Drives timers (retransmits, keepalive, clock sync). Call every ~10 ms.
    pub fn tick(&mut self, now_ms: u64) {
        self.last_now_ms = now_ms;
        self.conn.tick(now_ms);
        self.drain_net(now_ms);
    }

    /// Packs anything queued into datagrams now (call after sending game packets).
    pub fn flush(&mut self, now_ms: u64) {
        self.conn.flush(now_ms);
        if let Some(r) = self.recorder.as_mut() {
            r.flush_now_and_then(now_ms);
        }
    }

    pub fn poll_transmit(&mut self) -> Option<Vec<u8>> {
        self.conn.poll_transmit()
    }

    /// Whether the connection has stepped down to its next encryption
    /// mechanism and wants that one to start from a fresh local endpoint (true
    /// once per step down). A driver sends what [`Session::poll_transmit`]
    /// holds first, then rebinds to a new local port and reports it with
    /// [`Session::set_local_endpoint`], before the next tick. [`UdpDriver`]
    /// does this itself.
    ///
    /// [`UdpDriver`]: crate::udp::UdpDriver
    pub fn take_fresh_endpoint(&mut self) -> bool {
        self.conn.take_fresh_endpoint()
    }

    pub fn poll_event(&mut self) -> Option<SessionEvent> {
        self.events.pop_front()
    }

    pub fn disconnect(&mut self) {
        self.awaiting_new_user = false;
        self.awaiting_registration = false;
        self.conn.disconnect();
    }

    /// The yes to [`SessionEvent::NewUserRequired`]: sends the same login again,
    /// on the same connection, asking the zone to create the name with the
    /// password already given.
    ///
    /// The same connection, because ASSS (`core.c`: a failed login returns the
    /// player to `S_CONNECTED`, the one state a login is accepted in) and
    /// `oss-server` both keep it open for exactly this. Returns `false`, and sends
    /// nothing, when no offer is waiting.
    pub fn create_account(&mut self) -> bool {
        if !std::mem::take(&mut self.awaiting_new_user) {
            return false;
        }
        log::info!("asking the zone to create {:?}", self.cfg.name);
        self.new_user_sent = true;
        self.send_login();
        true
    }

    /// Whether [`SessionEvent::NewUserRequired`] is waiting for an answer.
    /// The code the zone let the login in with, once it has: `OK`, or another
    /// admitting code such as [`login_code::NO_SCORES`], which a zone sends when
    /// its billing server is down -- it let the player in without checking the
    /// password.
    pub fn admitted_with(&self) -> Option<u8> {
        self.admitted_with
    }

    pub fn new_user_offered(&self) -> bool {
        self.awaiting_new_user
    }

    /// Whether [`SessionEvent::RegistrationWanted`] is waiting for an answer.
    pub fn registration_wanted(&self) -> bool {
        self.awaiting_registration
    }

    /// Answers [`SessionEvent::RegistrationWanted`] with the form (C2S `0x17`),
    /// then goes on into the arena. Returns `false`, and sends nothing, when the
    /// zone has not asked or the form has already gone.
    ///
    /// Every answer the player gave goes in its own field. The rest of the
    /// packet is what the original clients filled in about the machine -- the
    /// processor, the Windows registered owner and organisation, and thirteen
    /// hardware strings -- and goes as zeros and empty strings: nothing about
    /// the computer leaves it.
    pub fn send_registration(&mut self, form: &RegistrationForm) -> bool {
        if !std::mem::take(&mut self.awaiting_registration) {
            return false;
        }
        let packet = registration_packet(form);
        self.send(&packet, true);
        self.go_arena();
        true
    }

    /// Declines [`SessionEvent::RegistrationWanted`]: sends nothing and goes on
    /// into the arena. Legal: the form is data the zone forwards if it comes,
    /// and ASSS and Subspace Server .NET both treat its absence as nothing
    /// happening. Returns `false` when the zone has not asked.
    pub fn skip_registration(&mut self) -> bool {
        if !std::mem::take(&mut self.awaiting_registration) {
            return false;
        }
        self.go_arena();
        true
    }

    fn send(&mut self, packet: &impl Packet, reliable: bool) {
        if self.playback {
            return;
        }
        self.buf.clear();
        packet.encode(&mut self.buf);
        let data = std::mem::take(&mut self.buf);
        if let Some(r) = self.recorder.as_mut() {
            r.client_packet(self.last_now_ms, &data);
        }
        self.conn.send(&data, reliable);
        self.buf = data;
    }

    fn drain_net(&mut self, now_ms: u64) {
        while let Some(ev) = self.conn.poll_event() {
            match ev {
                NetEvent::Connected => {
                    self.state = State::LoggingIn;
                    self.events.push_back(SessionEvent::Connected);
                    self.send_login();
                }
                NetEvent::Packet(p) => self.handle_packet(now_ms, &p),
                NetEvent::SizedProgress { received, total } => {
                    let name = self.transfer_name();
                    self.events.push_back(SessionEvent::TransferProgress {
                        name,
                        received,
                        total,
                    });
                }
                NetEvent::Disconnected(reason) => {
                    self.state = State::Closed;
                    self.events.push_back(SessionEvent::Closed(reason));
                }
                NetEvent::SizedIncomingCancelled => self.on_transfer_cancelled(),
                // Transfers this session sends; it sends none.
                NetEvent::SizedSent(_) | NetEvent::SizedCancelled(_) => {}
            }
        }
    }

    fn send_login(&mut self) {
        // Which form, and the fields that go with it, come from the profile: a
        // Continuum zone drops a 101-byte login from a connection that negotiated
        // Continuum encryption. See [`mod@client`].
        let form = self.cfg.client.login();
        // The profile and the cipher are chosen separately and have to agree: a zone
        // picks the login form it expects from the *encryption*, not from the packet's
        // type byte, and drops a mismatch with nothing on the wire to say why. This is
        // the one place both are in hand. `Connection::establish` sets the cipher,
        // and a ladder records which rung won, before `Connected` is pushed, and this
        // runs from that arm, so both are already known here.
        //
        // Logged, not asserted: with the automatic order the mechanism we end up with
        // is partly the *server's* choice (the strongest it answers), so a remote peer
        // can decide whether this fires — and in this repo network data never panics
        // the client. The send goes ahead; the zone's refusal is the real outcome and
        // this is the line that explains it.
        if let Some(complaint) = self.login_complaint(&form) {
            log::error!(
                "{complaint} (cipher {}); the zone will drop this login",
                self.conn.cipher_name().unwrap_or("?")
            );
        }
        // The name and password as the original client sends them: one
        // Windows-1252 byte a character (see [`windows_1252`]), copied into the
        // 32-byte field bounded by it -- at most 31 bytes, then NUL, so a zone
        // reading the field as a C string reads what was sent.
        //
        // A character with no Windows-1252 byte is not sent as anything else:
        // no login goes, the caller is told which field, and the connection is
        // closed. The log names the field and never the character -- one of
        // the password's would otherwise sit in a log file.
        // No empty password, ever, whoever asked: a zone counts one as a wrong
        // try towards its lock-out. One beginning with NUL is empty to a zone,
        // which reads the field as a C string. One of only spaces is sent as
        // given, byte for byte as the original does: the form and the command
        // line are where it is refused ([`password_is_sendable`]).
        if self.cfg.password.is_empty() || self.cfg.password.starts_with('\0') {
            log::warn!("login not sent: the password is empty");
            self.events.push_back(SessionEvent::LoginNotSent {
                message: "Enter your password",
            });
            self.conn.disconnect();
            return;
        }
        let (name, password) = match (
            windows_1252::encode(&self.cfg.name),
            windows_1252::encode(&self.cfg.password),
        ) {
            (Ok(name), Ok(password)) => (name, password),
            (name, _) => {
                let field = if name.is_err() { "name" } else { "password" };
                log::warn!(
                    "login not sent: the {field} has a character with no Windows-1252 byte, \
                     which no zone can receive"
                );
                self.events.push_back(SessionEvent::LoginNotSent {
                    message: if name.is_err() {
                        "The name has a character a zone cannot receive"
                    } else {
                        "The password has a character a zone cannot receive"
                    },
                });
                self.conn.disconnect();
                return;
            }
        };
        // A C string, as the originals copy it: it ends at its first NUL, and
        // nothing after that is sent.
        let bounded = |bytes: &[u8]| -> FixedStr<32> {
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
            FixedStr::new(&bytes[..end.min(31)])
        };
        // Four fields from offset 73 on are filled differently by the two
        // forms, and each is sent here as its own client sends it.
        let tail = if form.continuum_id.is_some() {
            LoginTail {
                unknown1: 0,
                // Zero, as a real client sends for an `INADDR_ANY` bind.
                bound_ip: 0,
                server_ip: self.endpoint.0,
                bound_port: self.endpoint.1,
            }
        } else {
            LoginTail::subspace(self.cfg.machine_id)
        };
        let login = Login {
            kind: form.kind,
            flags: u8::from(self.new_user_sent),
            name: bounded(&name),
            password: bounded(&password),
            machine_id: self.cfg.machine_id,
            connect_type: 4,
            timezone_bias: self.cfg.timezone_bias,
            unknown1: tail.unknown1,
            client_version: form.version,
            field444: 444,
            bound_ip: tail.bound_ip,
            // Zero. This used to repeat `machine_id`, and it is the one field
            // in this range ASSS reads (`core.c`, `p->permid = pkt->D2`), where
            // it feeds the alias database. See [`LoginTail::subspace`] for
            // what a SubSpace 1.34 client keeps here.
            permission_id: 0,
            server_ip: tail.server_ip,
            bound_port: tail.bound_port,
            redirect_id: self.cfg.redirect_id,
            using_proxy: 0,
            unused: 0,
            cont_id: form.continuum_id,
        };
        self.send(&login, true);
    }

    /// Enters the arena given at start ([`SessionConfig::arena`]), read as
    /// [`Session::change_arena`] reads `?go`'s: a number is that public arena.
    fn go_arena(&mut self) {
        let (arena_type, arena) = arena_target(self.cfg.arena.as_deref().unwrap_or("").trim());
        let go = GoArena {
            ship: self.cfg.ship.min(SPECTATOR),
            allow_audio: 0,
            obscenity_filter: 0,
            x_res: reported_size(self.cfg.resolution.0),
            y_res: reported_size(self.cfg.resolution.1),
            arena_type,
            arena,
            optional_graphics: self.optional_graphics(),
        };
        self.send(&go, true);
        self.state = State::EnteringArena;
    }

    /// Everyone riding `host` is off it.
    fn free_riders(&mut self, host: i16) {
        for p in self.players.values_mut().filter(|p| p.attached_to == host) {
            p.attached_to = -1;
        }
    }

    /// `pid` is off its host, and its turrets are off it.
    fn end_rides(&mut self, pid: i16) {
        if let Some(p) = self.players.get_mut(&pid) {
            p.attached_to = -1;
        }
        self.free_riders(pid);
    }

    fn handle_packet(&mut self, now_ms: u64, data: &[u8]) {
        if let Some(r) = self.recorder.as_mut() {
            r.server_packet(now_ms, data);
        }
        // Too short to name a host: you are off yours (nullspace
        // `OnCreateTurretLink`, MIT).
        if data.first() == Some(&s2c::kind::TURRET) && data.len() < s2c::Turret::LEN {
            if let Some(pid) = self.pid {
                if let Some(p) = self.players.get_mut(&pid) {
                    p.attached_to = -1;
                }
                self.events.push_back(SessionEvent::TakenOffHost { pid });
            }
            return;
        }
        let packet = match S2CPacket::decode(data) {
            Ok(p) => p,
            Err(e) => {
                self.on_unreadable(data.first().copied().unwrap_or(0), &e.to_string());
                return;
            }
        };
        match packet {
            S2CPacket::LoginText(t) => {
                let text = String::from_utf8_lossy(&t.text).trim().to_string();
                log::info!("the zone's login text: {text}");
                self.login_text = (!text.is_empty()).then_some(text);
            }
            S2CPacket::LoginResponse(r) => {
                // Once the zone has let the login in, the matter is settled: a
                // later answer -- a refusal above all -- is not acted on.
                if self.admitted_with.is_some() {
                    log::warn!(
                        "a login answer (code {:#04x}) after the login was let in: ignored",
                        r.code
                    );
                    return;
                }
                self.news_checksum = r.news_checksum;
                let zone_text = self.login_text.take();
                // [`login_code::NO_SCORES`] is a *success*: the zone let you in, but its
                // billing server is down so nothing you score will be kept. Continuum
                // enters and says so, and a zone whose biller is off is otherwise
                // unreachable -- a billerless subgame answers every login with it.
                // Entering silently would hide that from the player, so say it the way
                // the zone would: a green arena message.
                //
                // [`login_code::SPEC_ONLY`] is a success too: ASSS counts it with
                // the other two (`AUTH_IS_OK` in its `core.h`), and the player
                // enters to watch. This client refused it, so such a zone could
                // not be entered at all.
                // A zone that does not know the name offers to create it, and the
                // connection stays up for the answer: see `create_account`. Not
                // while playing a recording back, which holds the zone's side
                // only -- its next answer is already in it.
                if r.code == login_code::NEW_USER && !self.new_user_sent {
                    if self.playback {
                        return;
                    }
                    self.awaiting_new_user = true;
                    if self.cfg.new_user {
                        self.create_account();
                    } else {
                        self.events.push_back(SessionEvent::NewUserRequired {
                            name: self.cfg.name.clone(),
                            zone_text,
                        });
                    }
                    return;
                }
                if let Some(form) = login_admits(r.code, r.demo_data, self.cfg.name.is_empty()) {
                    self.admitted_with = Some(r.code);
                    // An offer to create the name that came first is settled:
                    // a yes to it now would send a second login.
                    if std::mem::take(&mut self.awaiting_new_user) {
                        log::info!("the zone let the login in after offering to create the name");
                    }
                    self.events.push_back(SessionEvent::LoggedIn);
                    let notice = match r.code {
                        login_code::NO_SCORES => Some("Scores are not available in this zone."),
                        login_code::SPEC_ONLY => {
                            Some("This zone lets you watch only: you cannot fly here.")
                        }
                        _ => None,
                    };
                    for text in notice.map(str::to_string).into_iter().chain(zone_text) {
                        self.events.push_back(SessionEvent::Chat {
                            kind: chat_type::ARENA,
                            pid: -1,
                            name: None,
                            text,
                            sound: 0,
                        });
                    }
                    // The form is answered on the connecting screen, so the
                    // arena waits for it; a recording has nobody to ask.
                    if form && !self.playback {
                        self.awaiting_registration = true;
                        self.events.push_back(SessionEvent::RegistrationWanted);
                    } else {
                        self.go_arena();
                    }
                } else {
                    self.events.push_back(SessionEvent::LoginFailed {
                        code: r.code,
                        message: login_message(r.code),
                        zone_text,
                    });
                    self.conn.disconnect();
                }
            }
            S2CPacket::PlayerId(p) => {
                // A new arena: forget the old one.
                self.pid = Some(p.pid);
                self.players.clear();
                self.last_report.clear();
                self.entering_done = false;
                self.last_position_ticks = None;
                self.flash_pending = false;
                self.events
                    .push_back(SessionEvent::EnteredArena { pid: p.pid });
            }
            S2CPacket::Settings(cs) => {
                self.settings_raw = data.to_vec();
                self.settings = Some(cs.clone());
                self.events.push_back(SessionEvent::Settings(cs));
                self.answer_held_check();
            }
            S2CPacket::PlayerEntering(pe) => {
                for d in pe.players {
                    let p = Player {
                        pid: d.pid,
                        name: fixed_to_string(d.name.as_bytes()),
                        squad: fixed_to_string(d.squad.as_bytes()),
                        ship: (d.ship as u8).min(SPECTATOR),
                        freq: d.freq,
                        kill_points: d.kill_points,
                        flag_points: d.flag_points,
                        wins: d.wins,
                        losses: d.losses,
                        flags: d.flags_carried,
                        attached_to: d.attached_to,
                        position: None,
                    };
                    let pid = p.pid;
                    self.players.insert(pid, p);
                    self.last_report.remove(&pid);
                    self.events.push_back(SessionEvent::PlayerEntered(pid));
                }
            }
            S2CPacket::PlayerLeaving(p) => {
                self.end_rides(p.pid);
                self.players.remove(&p.pid);
                self.last_report.remove(&p.pid);
                self.events.push_back(SessionEvent::PlayerLeft(p.pid));
            }
            S2CPacket::MapFilename(m) => {
                let (name, checksum) = match &m {
                    MapFilename::Single { name, checksum } => {
                        (fixed_to_string(name.as_bytes()), *checksum)
                    }
                    MapFilename::Files(files) => match files.first() {
                        Some(f) => (fixed_to_string(f.name.as_bytes()), f.checksum),
                        None => return,
                    },
                };
                self.files = match &m {
                    // An entry with no name, checksum or size is a slot the zone
                    // keeps but does not offer. A subgame zone was seen listing
                    // one to a client that had not asked for optional files,
                    // which keeps the indices after it the same; asked for anyway,
                    // it sent the file behind the slot, under a name the list
                    // never gave. Real Continuum is not known to ask for one. It
                    // is skipped; the indices of the others are kept as they are.
                    MapFilename::Files(files) => files
                        .iter()
                        .enumerate()
                        .skip(1)
                        .filter(|(_, f)| !fixed_to_string(f.name.as_bytes()).is_empty())
                        .map(|(i, f)| ArenaFile {
                            index: i.min(u16::MAX as usize) as u16,
                            name: fixed_to_string(f.name.as_bytes()),
                            checksum: f.checksum,
                            size: f.size,
                        })
                        .collect(),
                    MapFilename::Single { .. } => Vec::new(),
                };
                self.files_accepted.clear();
                self.files_bad.clear();
                self.downloads.clear();
                self.map = Some(MapInfo {
                    name: name.clone(),
                    checksum,
                    tiles: None,
                    tiles_crc32: None,
                    bad_downloads: 0,
                });
                if self.state == State::EnteringArena || self.state == State::Playing {
                    self.state = State::WaitingForMap;
                }
                self.events
                    .push_back(SessionEvent::MapNeeded { name, checksum });
                if !self.files.is_empty() {
                    self.events
                        .push_back(SessionEvent::FilesListed(self.files.clone()));
                }
            }
            S2CPacket::IncomingFile(f) => self.on_news(&f.name, &f.data),
            S2CPacket::MapData(m) => {
                let name = fixed_to_string(m.name.as_bytes());
                let is_map = self
                    .map
                    .as_ref()
                    .is_some_and(|i| i.name.eq_ignore_ascii_case(&name));
                // Routed by name only. A file the arena did not list is not the map,
                // whatever is being fetched: taking one for the map used to replace
                // a good map with an LVZ's bytes, and the next security answer then
                // carried a map checksum the zone could not accept.
                if is_map {
                    self.on_map_data(&m.data);
                } else if let Some(f) = self.file_named(&name).cloned() {
                    self.on_file_data(&f, m.data);
                } else {
                    log::info!("the zone sent {name:?}, a file this arena does not list; ignored");
                    return;
                }
                self.downloading = None;
                self.next_download();
            }
            S2CPacket::FlagLocation(f) => self.events.push_back(SessionEvent::FlagLocation {
                id: f.flag_id,
                x: f.x,
                y: f.y,
                freq: f.freq,
            }),
            S2CPacket::FlagPickup(f) => {
                let id = f.flag_id as u16;
                // Carried (not turf) flags count toward the carrier's total.
                let carry = self.settings.as_ref().is_some_and(|s| s.carry_flags() > 0);
                if carry
                    && !self.turf_flags.contains(&id)
                    && let Some(p) = self.players.get_mut(&f.pid)
                {
                    p.flags = p.flags.saturating_add(1);
                }
                self.events
                    .push_back(SessionEvent::FlagPickup { id, pid: f.pid });
            }
            S2CPacket::FlagDrop(f) => {
                if let Some(p) = self.players.get_mut(&f.pid) {
                    p.flags = 0;
                }
                self.events
                    .push_back(SessionEvent::FlagsDropped { pid: f.pid });
            }
            S2CPacket::FlagVictory(v) => {
                for p in self.players.values_mut() {
                    p.flags = 0;
                }
                self.events.push_back(SessionEvent::FlagVictory {
                    freq: v.freq,
                    points: v.points,
                });
            }
            S2CPacket::TurfFlags(t) => {
                self.turf_flags = (0..t.owners.len().min(u16::MAX as usize) as u16).collect();
                self.events.push_back(SessionEvent::TurfFlags(t.owners));
            }
            S2CPacket::PeriodicReward(r) => self.events.push_back(SessionEvent::FlagReward(
                r.rewards.iter().map(|r| (r.freq, r.points)).collect(),
            )),
            S2CPacket::Ball(b) => self.events.push_back(SessionEvent::Ball(b)),
            S2CPacket::SoccerGoal(g) => self.events.push_back(SessionEvent::Goal {
                freq: g.freq,
                points: g.points,
            }),
            S2CPacket::Turret(t) => {
                if let Some(p) = self.players.get_mut(&t.pid) {
                    p.attached_to = t.host;
                }
                self.events.push_back(SessionEvent::Attached {
                    pid: t.pid,
                    host: t.host,
                });
            }
            S2CPacket::TurretKickoff(t) => {
                self.free_riders(t.pid);
                self.events
                    .push_back(SessionEvent::TurretsDetached { pid: t.pid });
            }
            S2CPacket::Bricks(b) => self.events.push_back(SessionEvent::Bricks(b.bricks)),
            S2CPacket::Koth(k) => self.events.push_back(SessionEvent::Crown {
                on: k.action != 0,
                ticks: k.time,
                pid: k.pid,
            }),
            S2CPacket::SetKothTimer(t) => self.events.push_back(SessionEvent::CrownTimer {
                ticks: t.time,
                add: false,
            }),
            S2CPacket::AddKothTime(t) => self.events.push_back(SessionEvent::CrownTimer {
                ticks: t.time,
                add: true,
            }),
            S2CPacket::ToggleObjects(t) => self.events.push_back(SessionEvent::ObjectsToggled(
                t.toggles.iter().map(|t| (t.id(), t.on())).collect(),
            )),
            S2CPacket::MoveObjects(m) => self
                .events
                .push_back(SessionEvent::ObjectsChanged(m.changes)),
            S2CPacket::EnteringArena(_) => {
                self.entering_done = true;
                self.answer_held_check();
                self.maybe_playing();
            }
            S2CPacket::Security(s) => self.on_security(now_ms, &s),
            S2CPacket::Position(p) => {
                let now_ticks = self.server_ticks(now_ms);
                let pid = p.player_id as i16;
                let energy = match p.tail {
                    oss_proto::PositionTail::Energy(e) => Some(e),
                    oss_proto::PositionTail::Extra(x) => Some(x.energy),
                    oss_proto::PositionTail::None => None,
                };
                self.update_position(
                    Some(now_ticks),
                    pid,
                    RemotePosition {
                        x: p.x,
                        y: p.y,
                        x_speed: p.x_speed,
                        y_speed: p.y_speed,
                        rotation: (p.rotation as u8) % 40,
                        status: p.status,
                        bounty: p.bounty as u16,
                        energy,
                        server_ticks: extend_ticks(now_ticks, p.time),
                        c2s_latency: p.c2s_latency,
                        weapon: None,
                    },
                );
            }
            S2CPacket::Weapon(w) => {
                self.weapons_received = self.weapons_received.wrapping_add(1);
                let now_ticks = self.server_ticks(now_ms);
                self.update_position(
                    Some(now_ticks),
                    w.player_id as i16,
                    RemotePosition {
                        x: w.x,
                        y: w.y,
                        x_speed: w.x_speed,
                        y_speed: w.y_speed,
                        rotation: (w.rotation as u8) % 40,
                        status: w.status,
                        bounty: w.bounty,
                        energy: None,
                        server_ticks: extend_ticks(now_ticks, w.time),
                        c2s_latency: w.c2s_latency,
                        weapon: (w.weapon.kind() != 0).then_some(w.weapon),
                    },
                );
            }
            S2CPacket::BatchedSmallPositions(b) => {
                let now_ticks = self.server_ticks(now_ms);
                for e in &b.entries {
                    self.batched_position(now_ticks, e.pid as i16, &e.motion, None);
                }
            }
            S2CPacket::BatchedLargePositions(b) => {
                let now_ticks = self.server_ticks(now_ms);
                for e in &b.entries {
                    self.batched_position(now_ticks, e.pid as i16, &e.motion, Some(e.status));
                }
            }
            S2CPacket::ShipChange(c) => {
                let ship = (c.ship as u8).min(SPECTATOR);
                self.end_rides(c.pid);
                if let Some(p) = self.players.get_mut(&c.pid) {
                    p.ship = ship;
                    p.freq = c.freq;
                    p.position = None;
                }
                if Some(c.pid) == self.pid {
                    // A new ship starts at a spawn point: place it, don't glide
                    // it. A spectator sends no flash.
                    self.flash_pending = ship != SPECTATOR;
                }
                self.events.push_back(SessionEvent::ShipChanged {
                    pid: c.pid,
                    ship,
                    freq: c.freq,
                });
            }
            S2CPacket::FreqChange(c) => {
                self.end_rides(c.pid);
                if let Some(p) = self.players.get_mut(&c.pid) {
                    p.freq = c.freq;
                }
                self.events.push_back(SessionEvent::FreqChanged {
                    pid: c.pid,
                    freq: c.freq,
                });
            }
            S2CPacket::Kill(k) => {
                // Score the kill the way Continuum clients do: the killer gets the
                // bounty as points and a win, the killed a loss and drops its flags.
                self.end_rides(k.killed);
                if let Some(p) = self.players.get_mut(&k.killed) {
                    p.losses = p.losses.saturating_add(1);
                    p.flags = 0;
                }
                if let Some(p) = self.players.get_mut(&k.killer) {
                    p.wins = p.wins.saturating_add(1);
                    p.kill_points = p.kill_points.saturating_add(k.bounty.max(0) as i32);
                    if k.killer != k.killed {
                        p.flags = p.flags.saturating_add(k.flags.max(0));
                    }
                }
                self.events.push_back(SessionEvent::Kill {
                    killer: k.killer,
                    killed: k.killed,
                    bounty: k.bounty,
                    green: k.green,
                })
            }
            S2CPacket::ScoreUpdate(u) => {
                if let Some(p) = self.players.get_mut(&u.pid) {
                    p.kill_points = u.kill_points;
                    p.flag_points = u.flag_points;
                    p.wins = u.kills;
                    p.losses = u.deaths;
                }
            }
            S2CPacket::ScoreReset(r) => {
                for p in self.players.values_mut() {
                    if r.pid == -1 || r.pid == p.pid {
                        (p.kill_points, p.flag_points, p.wins, p.losses) = (0, 0, 0, 0);
                    }
                }
            }
            S2CPacket::Chat(c) => {
                let ChatBody {
                    kind,
                    sound,
                    pid,
                    text,
                } = c.0;
                let name = self.players.get(&pid).map(|p| p.name.clone());
                let text = String::from_utf8_lossy(&text).into_owned();
                self.events.push_back(SessionEvent::Chat {
                    kind,
                    pid,
                    name,
                    text,
                    sound,
                });
            }
            // The server moves your ship: other players should see it placed there.
            // A spectator has no ship to place.
            S2CPacket::WarpTo(w) => {
                self.flash_pending |= self.in_a_ship();
                self.events
                    .push_back(SessionEvent::WarpTo { x: w.x, y: w.y });
            }
            S2CPacket::ShipReset(_) => {
                self.flash_pending |= self.in_a_ship();
                self.events.push_back(SessionEvent::ShipReset);
            }
            S2CPacket::PrizeReceive(p) => self.events.push_back(SessionEvent::PrizeReceived {
                count: p.count,
                prize: p.prize,
            }),
            S2CPacket::Green(g) => self.events.push_back(SessionEvent::GreenTaken {
                pid: g.pid,
                x: g.x,
                y: g.y,
                prize: g.prize,
            }),
            S2CPacket::KeepAlive(_) => {}
            S2CPacket::SpeedStats(_) => self.events.push_back(SessionEvent::SpeedGameOver),
            S2CPacket::ArenaList(list) => {
                let arenas = list
                    .arenas
                    .iter()
                    .map(|a| ArenaListed {
                        name: fixed_to_string(&a.name),
                        players: a.population.unsigned_abs(),
                        yours: a.population < 0,
                    })
                    .collect();
                self.events.push_back(SessionEvent::ArenaList(arenas));
            }
            S2CPacket::Redirect(r) => self.on_redirect(&r),
            other => self.events.push_back(SessionEvent::Other(Box::new(other))),
        }
    }

    /// Takes a position report for `pid`, unless it is out of order or its stamp
    /// is bad. `now_ticks` is the server clock now. Playing a recording back
    /// skips the check against it: the replay's clock follows the recorder's own
    /// position stamps once one has been fed, but until then it is the clock noted
    /// when recording started, often from before the time sync and far from the
    /// stamps.
    ///
    /// The two tests are the original client's (nullspace
    /// `IsNewerPositionPacket` and the check before it, MIT): a stamp
    /// [`FUTURE_STAMP`] ticks or more ahead of the clock is thrown away, so one bad
    /// stamp cannot get in; and a report older than the last one is dropped only
    /// when it is *slightly* older, so that if a bad stamp did get in, the next
    /// good one, being far from it, replaces it instead of every later report
    /// being refused as out of order for minutes.
    ///
    /// "Older" compares when each report was *sent*: a full report's stamp is when
    /// the server passed it on, a batched entry's when the player sent it, so the
    /// full report's latency byte comes off first. The original compares the
    /// stamps as they come, which drops every batched entry sent less than the
    /// sender's upload time after a full report: several, for a player on a slow
    /// line, after each one.
    ///
    /// A report carrying a shot is the exception and compares stamps as they come,
    /// as the original does. Servers pass a shot on even when its position is
    /// older than the last one, stamped when they pass it on; by when it was sent
    /// it would be refused, and the shot would never be fired.
    fn update_position(&mut self, now_ticks: Option<u32>, pid: i16, pos: RemotePosition) {
        if !self.playback
            && now_ticks
                .is_some_and(|now| pos.server_ticks.wrapping_sub(now) as i32 >= FUTURE_STAMP)
        {
            self.shot_not_taken(pid, pos);
            return;
        }
        let shot = pos.weapon.is_some();
        let when = |r: &RemotePosition| {
            if shot {
                r.server_ticks
            } else {
                r.server_ticks.wrapping_sub(r.c2s_latency as u32)
            }
        };
        let Some(p) = self.players.get_mut(&pid) else {
            return;
        };
        if let Some(old) = self.last_report.get(&pid) {
            let newer = when(&pos).wrapping_sub(when(old)) as i32;
            if (-STAMP_RESYNC..0).contains(&newer) {
                self.shot_not_taken(pid, pos);
                return;
            }
        }
        p.position = Some(pos);
        self.last_report.insert(pid, pos);
        self.events.push_back(SessionEvent::PlayerMoved(pid, pos));
    }

    /// A report not taken still fires its shot ([`SessionEvent::PlayerShot`]).
    fn shot_not_taken(&mut self, pid: i16, pos: RemotePosition) {
        if pos.weapon.is_some() && self.players.contains_key(&pid) {
            self.events.push_back(SessionEvent::PlayerShot(pid, pos));
        }
    }

    /// One entry of an S2C `0x39`/`0x3A` batched position packet, which zones
    /// can send for most of a player's movement, with a full `0x28`/`0x05` only
    /// now and then. As the original
    /// client reads it (nullspace `OnBatchedSmallPositionPacket` and
    /// `OnBatchedLargePositionPacket`, MIT):
    ///
    /// - position, velocity and rotation come from the entry;
    /// - the stamp is 10 bits, and it is the sender's own time, so there is no
    ///   latency byte to add: the age is the clock's distance from it alone;
    /// - bounty and energy are not carried, so they stay as they were;
    /// - the stamp tests are the same as for any other report.
    ///
    /// A large entry carries status bits 0-5 and keeps bits 6-7 from before, as
    /// the original does. A small entry carries no status, and differs from the
    /// original, which keeps the status it had: servers send a small entry only
    /// while the player's status is 0, any other status going as a large entry
    /// (stealth and cloak included), so it means 0. Kept, a cloak or stealth
    /// turned off, or a safe zone left, since the last full report would stay
    /// shown until the next one, up to two seconds later.
    fn batched_position(
        &mut self,
        now_ticks: u32,
        pid: i16,
        m: &oss_proto::common::PackedMotion,
        status: Option<u8>,
    ) {
        let Some(player) = self.players.get(&pid) else {
            return;
        };
        let last = player.position;
        let status = status.map_or(0, |s| (s & 0x3F) | (last.map_or(0, |p| p.status) & 0xC0));
        self.update_position(
            Some(now_ticks),
            pid,
            RemotePosition {
                x: m.x as i16,
                y: m.y as i16,
                x_speed: m.x_speed,
                y_speed: m.y_speed,
                rotation: m.rotation % 40,
                status,
                bounty: last.map_or(0, |p| p.bounty),
                energy: last.and_then(|p| p.energy),
                server_ticks: extend_stamp(now_ticks, m.time as u32, 10),
                c2s_latency: 0,
                weapon: None,
            },
        );
    }

    fn maybe_playing(&mut self) {
        let map_ready = self.map.as_ref().is_none_or(|m| m.tiles.is_some());
        if self.entering_done
            && map_ready
            && self.state != State::Playing
            && self.state != State::Closed
        {
            self.state = State::Playing;
            // Entering in a ship: the first update places it (the original client's first
            // packet in an arena carries the flash). Entering as a spectator drops
            // any flash left from before.
            self.flash_pending = self.in_a_ship();
            self.events.push_back(SessionEvent::Playing);
        }
    }

    /// Whether you are flying a ship (not spectating, and known to the arena).
    fn in_a_ship(&self) -> bool {
        self.me().is_some_and(|p| p.ship != SPECTATOR)
    }

    /// S2C `0x3B`: the zone sends the player on to another zone. Hang up on this
    /// one and say where to go; the caller connects (see
    /// [`SessionEvent::Redirected`]). A recording played back reports it and
    /// carries on, since what came after is already in the recording.
    fn on_redirect(&mut self, r: &s2c::Redirect) {
        let Some((addr, arena)) = redirect_target(r) else {
            log::warn!(
                "the zone sent a redirect with no usable address ({}.{}.{}.{} port {}); ignored",
                r.ip[0],
                r.ip[1],
                r.ip[2],
                r.ip[3],
                r.port
            );
            return;
        };
        log::info!(
            "the zone redirects to {addr}, {}",
            arena.as_deref().map_or_else(
                || "any public arena".to_string(),
                |a| format!("arena {a:?}")
            )
        );
        if !self.playback {
            self.disconnect();
        }
        self.events.push_back(SessionEvent::Redirected {
            server: addr.to_string(),
            arena,
            login_id: r.login_id,
        });
    }

    /// Offers a cached copy of the map named in [`SessionEvent::MapNeeded`]. Returns
    /// false (and changes nothing) if it doesn't match the server's checksum.
    /// A copy that matches but does not read as a map ends the visit
    /// ([`SessionEvent::MapRejected`]), since downloading it would only bring
    /// the same bytes.
    pub fn use_cached_map(&mut self, data: &[u8]) -> bool {
        let Some(info) = self.map.as_ref() else {
            return false;
        };
        if checksum::crc32(data) != info.checksum {
            return false;
        }
        let name = info.name.clone();
        self.set_map(name, data.to_vec(), false);
        true
    }

    /// Asks the server for the map named in [`SessionEvent::MapNeeded`].
    pub fn download_map(&mut self) {
        self.request_download(0);
    }

    /// A map or file transfer is running or queued. Servers put a player who
    /// requests a file into spectator mode, so take a ship only after this is false.
    pub fn downloads_pending(&self) -> bool {
        self.downloading.is_some() || !self.downloads.is_empty()
    }

    /// The extra files (LVZ) the arena listed.
    pub fn files(&self) -> &[ArenaFile] {
        &self.files
    }

    fn file_named(&self, name: &str) -> Option<&ArenaFile> {
        self.files
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
    }

    /// Offers a cached copy of extra file `name`; accepted (and reported as
    /// [`SessionEvent::FileReady`]) when its CRC matches the server's.
    pub fn use_cached_file(&mut self, name: &str, data: &[u8]) -> bool {
        let Some(f) = self.file_named(name) else {
            return false;
        };
        if checksum::crc32(data) != f.checksum {
            return false;
        }
        let name = f.name.clone();
        self.files_accepted.insert(f.index);
        if let Some(r) = self.recorder.as_mut() {
            r.file(self.last_now_ms, &name, data);
        }
        self.events.push_back(SessionEvent::FileReady {
            name,
            data: data.to_vec(),
            downloaded: false,
        });
        true
    }

    /// CRC-32 of the zone's news file, from the login reply; 0 means the zone has
    /// no news. Continuum compares this with its cached `news.txt` and only then
    /// asks (mervbot `clientprot.cpp`, which does the same).
    pub fn news_checksum(&self) -> u32 {
        self.news_checksum
    }

    /// Asks for the zone's news file (C2S `0x0D`). It arrives as an S2C `0x10`
    /// with an all-zero name, zlib-compressed, and is reported as
    /// [`SessionEvent::News`]. Does nothing when the zone has no news.
    pub fn request_news(&mut self) {
        if self.news_checksum == 0 || self.news_pending {
            return;
        }
        self.news_pending = true;
        self.send(&c2s::NewsRequest {}, true);
    }

    /// Asks for the news file only when the zone has one and `cached` (this
    /// zone's last `news.txt`, if kept) does not already match its checksum. This
    /// is what Continuum does, and mervbot with it.
    pub fn request_news_if_new(&mut self, cached: Option<&[u8]>) {
        if self.news_checksum == 0 {
            return;
        }
        if cached.is_some_and(|d| checksum::crc32(d) == self.news_checksum) {
            return;
        }
        self.request_news();
    }

    /// The screen size, in game pixels, that the next arena entry reports.
    ///
    /// The size goes to the zone only in the arena login (C2S `0x01`), as with the
    /// original clients: no other packet a client sends carries it, and ASSS sets
    /// a player's size from that packet alone (`arenaman.c`). A zone decides from it how far away a ship may be and still
    /// be sent at full rate, so a size kept from before a resize leaves the edge
    /// of a larger window on the slow feed. A new size takes effect at the next
    /// entry ([`Session::change_arena`], or the zone moving you), not mid-arena:
    /// sending the login again would enter the arena again.
    pub fn set_resolution(&mut self, resolution: (u16, u16)) {
        self.cfg.resolution = resolution;
    }

    /// The screen size the next arena entry reports ([`Session::set_resolution`]).
    pub fn resolution(&self) -> (u16, u16) {
        self.cfg.resolution
    }

    /// Changes arena, as Continuum's `?go` does: no argument (or an empty one) for
    /// any public arena, a number for that public arena, any other text for a named
    /// arena. nullspace `ChatController::HandleInputCommands`.
    pub fn change_arena(&mut self, arena: &str) {
        let arena = arena.trim();
        let (arena_type, name) = arena_target(arena);
        self.cfg.arena = (!arena.is_empty()).then(|| arena.to_string());
        let ship = self.me().map_or(self.cfg.ship, |p| p.ship).min(SPECTATOR);
        let go = GoArena {
            ship,
            allow_audio: 0,
            obscenity_filter: 0,
            x_res: reported_size(self.cfg.resolution.0),
            y_res: reported_size(self.cfg.resolution.1),
            arena_type,
            arena: name,
            optional_graphics: self.optional_graphics(),
        };
        self.send(&go, true);
        self.state = State::EnteringArena;
    }

    /// The arena-entry packet's optional-graphics byte, chosen by the kind of
    /// connection (see [`SessionConfig::want_lvz`] for what the byte does).
    ///
    /// - **Continuum-encrypted**: `0`. The zone already lists a Continuum client
    ///   every file it needs; the byte would add the ones the arena marks
    ///   optional, which real Continuum is never sent. A player there downloaded
    ///   3.3 MB entering one arena, more than Continuum would have.
    /// - **Any other kind**: `1`, because for a client the zone does not take for
    ///   Continuum the byte is the only way to be offered any graphics at all.
    /// - **Not wanted at all** (a bot): no byte, the shorter form of the packet.
    fn optional_graphics(&self) -> Option<u8> {
        if !self.cfg.want_lvz {
            return None;
        }
        let continuum = matches!(self.conn.cipher_kind(), Some(CipherKind::Continuum));
        Some(u8::from(!continuum))
    }

    /// Downloads extra file `name`. Transfers run one at a time, after the map.
    pub fn download_file(&mut self, name: &str) {
        if let Some(index) = self.file_named(name).map(|f| f.index) {
            self.request_download(index);
        }
    }

    fn request_download(&mut self, index: u16) {
        if self.downloads.contains(&index) {
            return;
        }
        self.downloads.push_back(index);
        self.next_download();
    }

    /// What the transfer in flight is fetching: index 0 is the arena's map, anything
    /// else one of the files it listed.
    fn transfer_name(&self) -> String {
        match self.downloading {
            Some(0) => self
                .map
                .as_ref()
                .map(|m| m.name.clone())
                .unwrap_or_default(),
            Some(i) => self
                .files
                .iter()
                .find(|f| f.index == i)
                .map(|f| f.name.clone())
                .unwrap_or_default(),
            None => String::new(),
        }
    }

    fn next_download(&mut self) {
        if self.downloading.is_some() {
            return;
        }
        if let Some(index) = self.downloads.pop_front() {
            self.downloading = Some(index);
            let index = (index != 0).then_some(index);
            self.send(&MapRequest { index }, true);
        }
    }

    /// S2C `0x10`. An all-zero name is the news file; anything else is a file
    /// transfer this client never starts, so it is only logged.
    fn on_news(&mut self, name: &FixedStr<16>, data: &[u8]) {
        let name = fixed_to_string(name.as_bytes());
        if !name.is_empty() {
            log::debug!("ignoring an incoming file we did not ask for: {name}");
            return;
        }
        self.news_pending = false;
        let text = match map::inflate(data) {
            Ok(d) => d,
            Err(e) => {
                log::warn!("the zone's news file is corrupt: {e}");
                return;
            }
        };
        // News is plain text; zones write it in the Windows code page, so anything
        // that is not UTF-8 is read as Latin-1 rather than dropped.
        let text = match String::from_utf8(text) {
            Ok(t) => t,
            Err(e) => e.into_bytes().iter().map(|&b| b as char).collect(),
        };
        self.events.push_back(SessionEvent::News(text));
    }

    /// A listed file arrived. It is used only if its CRC is the one the zone
    /// listed, as the map is: a damaged copy is asked for once more, and a second
    /// one leaves the file out ([`SessionEvent::FileRejected`]). The visit goes
    /// on without it, since no answer to the zone depends on the files.
    fn on_file_data(&mut self, file: &ArenaFile, data: Vec<u8>) {
        if self.files_accepted.contains(&file.index) {
            log::debug!(
                "{} arrived again; keeping the copy already checked",
                file.name
            );
            return;
        }
        let got = checksum::crc32(&data);
        if got == file.checksum {
            self.files_accepted.insert(file.index);
            if let Some(r) = self.recorder.as_mut() {
                r.file(self.last_now_ms, &file.name, &data);
            }
            self.events.push_back(SessionEvent::FileReady {
                name: file.name.clone(),
                data,
                downloaded: true,
            });
            return;
        }
        let problem = format!(
            "its checksum is {got:08x}, not the {:08x} the zone listed",
            file.checksum
        );
        self.file_copy_failed(file, problem);
    }

    /// A copy of a listed file could not be used (`problem` says why): asked for
    /// once more, ahead of the queue, and left out after the second.
    fn file_copy_failed(&mut self, file: &ArenaFile, problem: String) {
        let bad = self.files_bad.entry(file.index).or_insert(0);
        *bad = bad.saturating_add(1);
        let bad = *bad;
        if self.playback {
            log::warn!(
                "{} in the recording is damaged ({problem}); not used",
                file.name
            );
        } else if bad < MAX_BAD_FILE_DOWNLOADS {
            log::warn!(
                "{} arrived damaged ({problem}); asking for it again",
                file.name
            );
            self.downloads.retain(|&i| i != file.index);
            self.downloads.push_front(file.index);
        } else {
            log::warn!(
                "{} arrived damaged again ({problem}); left out of this arena",
                file.name
            );
            self.events.push_back(SessionEvent::FileRejected {
                name: file.name.clone(),
                reason: problem,
            });
        }
    }

    /// The map arrived. It is used only if its CRC is the one the zone announced:
    /// the map is part of every security answer, so a map known to be wrong would
    /// be an answer known to be wrong. A damaged copy is asked for once more; a
    /// second one ends the visit with [`SessionEvent::MapRejected`], and any
    /// security check waiting for the map is never answered.
    fn on_map_data(&mut self, compressed: &[u8]) {
        let Some(info) = self.map.as_ref() else {
            return;
        };
        if info.tiles.is_some() {
            // A repeat of a map already accepted changes nothing.
            log::debug!(
                "map {} arrived again; keeping the copy already checked",
                info.name
            );
            return;
        }
        let name = info.name.clone();
        let expected = info.checksum;
        let problem = match map::inflate(compressed) {
            Ok(data) => {
                let got = checksum::crc32(&data);
                if got == expected {
                    self.set_map(name, data, true);
                    return;
                }
                format!("its checksum is {got:08x}, not the {expected:08x} the zone announced")
            }
            Err(e) => format!("it does not decompress ({e})"),
        };
        self.map_copy_failed(name, problem);
    }

    /// A copy of the map could not be used (`problem` says why): asked for once
    /// more, ahead of the queue, and after the second the visit ends.
    fn map_copy_failed(&mut self, name: String, problem: String) {
        let bad = match self.map.as_mut() {
            Some(info) => {
                info.bad_downloads = info.bad_downloads.saturating_add(1);
                info.bad_downloads
            }
            None => return,
        };
        if self.playback {
            // A recording is played as it was; there is no zone to ask again.
            log::warn!("map {name} in the recording is damaged ({problem}); not used");
        } else if bad < MAX_BAD_MAP_DOWNLOADS {
            log::warn!("map {name} arrived damaged ({problem}); asking for it again");
            // Ahead of any files still queued: a security check may be waiting
            // for the map, and the files are not.
            self.downloads.retain(|&i| i != 0);
            self.downloads.push_front(0);
        } else {
            self.reject_map(name, format!("arrived damaged twice ({problem})"));
        }
    }

    /// The transfer in flight was cancelled: by the zone, or by the transport
    /// because it was not a transfer it could take (too large, or inconsistent
    /// from one piece to the next). Nothing more will arrive for that request,
    /// so it counts as a damaged copy: asked for again once, then the map is
    /// refused or the file left out. Before this, the session kept waiting for
    /// it, a security check held for the map was never answered, and the
    /// client never left its download screen.
    ///
    /// The retry is not swallowed by the transport's "ignore the rest of the
    /// cancelled transfer" state: the zone acknowledges the cancel (`00 0C`,
    /// ASSS `net.c` and oss-net alike), which clears it, before it can answer
    /// the new request.
    fn on_transfer_cancelled(&mut self) {
        self.on_transfer_failed("its transfer was cancelled");
    }

    /// The request in flight will bring nothing usable (`problem` says why).
    fn on_transfer_failed(&mut self, problem: &str) {
        let Some(index) = self.downloading.take() else {
            log::debug!("a transfer nobody asked for failed ({problem})");
            return;
        };
        let problem = problem.to_string();
        if index == 0 {
            match self.map.as_ref() {
                Some(m) if m.tiles.is_none() => {
                    let name = m.name.clone();
                    self.map_copy_failed(name, problem);
                }
                _ => {}
            }
        } else if let Some(f) = self.files.iter().find(|f| f.index == index).cloned()
            && !self.files_accepted.contains(&index)
        {
            self.file_copy_failed(&f, problem);
        }
        if self.state != State::Closed {
            self.next_download();
        }
    }

    /// Ends the visit because the map cannot be used ([`SessionEvent::MapRejected`]):
    /// every security answer carries the map, so playing on would only answer
    /// with a checksum known to be wrong. A check waiting for the map stays
    /// unanswered. Playback, which has no zone to answer, only logs it.
    fn reject_map(&mut self, name: String, reason: String) {
        if self.playback {
            log::warn!("map {name} in the recording {reason}; not used");
            return;
        }
        log::error!("map {name} {reason}; leaving the zone");
        self.downloads.clear();
        self.events
            .push_back(SessionEvent::MapRejected { name, reason });
        self.disconnect();
    }

    fn set_map(&mut self, name: String, data: Vec<u8>, downloaded: bool) {
        // Its CRC is the zone's, so another copy would be the same bytes: there
        // is nothing to ask for again. An empty map in its place would answer
        // every check with a checksum known to be wrong.
        let tiles = match oss_formats::Level::parse(&data) {
            // The grid as servers hold it, with large asteroids, stations and
            // wormholes covering their whole area. ASSS (`mapdata.c`,
            // `read_plain_tile_data`), Subspace Server .NET (`BasicLvl.cs`,
            // `ReadPlainTileData`) and oss-server all compute the checksum
            // they expect from that grid; the plain one differs wherever an
            // object covers a wall listed before it.
            Ok(level) => level.server_tile_grid().0.cells().to_vec(),
            Err(e) => {
                self.reject_map(
                    name,
                    format!("has the zone's checksum but does not read as a map ({e})"),
                );
                return;
            }
        };
        if let Some(info) = self.map.as_mut() {
            info.tiles_crc32 = Some(checksum::map_crc32(&tiles));
            info.tiles = Some(tiles);
        }
        if let Some(r) = self.recorder.as_mut() {
            r.file(self.last_now_ms, &name, &data);
        }
        self.events.push_back(SessionEvent::MapReady {
            name,
            data,
            downloaded,
        });
        self.answer_held_check();
        self.maybe_playing();
    }

    fn on_security(&mut self, now_ms: u64, s: &s2c::Security) {
        self.events.push_back(SessionEvent::Seeds {
            green_seed: s.green_seed,
            door_seed: s.door_seed,
            timestamp: s.timestamp,
        });
        if s.key == 0 {
            log::debug!("seeds only: no security challenge");
            return;
        }
        if self.check_must_wait() {
            log::info!(
                "{}",
                challenge_line(s.key, Challenge::Waiting(self.waiting_for()))
            );
            self.pending_security = Some(s.key);
        } else {
            self.answer_security(now_ms, s.key);
        }
    }

    /// What a held security check is waiting for, in the order
    /// [`Session::check_must_wait`] tests it.
    fn waiting_for(&self) -> &'static str {
        if self.settings_raw.is_empty() {
            "the arena's settings"
        } else if self.map.is_some() {
            "the map"
        } else {
            "the end of the arena entry"
        }
    }

    /// Whether a security check has to wait: for the arena's settings, which
    /// every answer checksums; for a map the zone announced and that is still on
    /// its way; or, with no map announced, for the end of the arena entry
    /// (S2C `0x02`), since servers announce the map before it (ASSS
    /// `arenaman.c` sends `0x29`, then `0x02`) and only then is "no map" known.
    /// Answering earlier would send a checksum known to be wrong, where it
    /// used to send 0 for missing settings.
    fn check_must_wait(&self) -> bool {
        self.settings_raw.is_empty()
            || match &self.map {
                Some(m) => m.tiles.is_none(),
                None => !self.entering_done,
            }
    }

    /// Answers a held security check once nothing it needs is missing.
    fn answer_held_check(&mut self) {
        if self.pending_security.is_some() && !self.check_must_wait() {
            let key = self.pending_security.take().expect("checked above");
            self.answer_security(self.last_now_ms, key);
        }
    }

    /// A packet of a known type that did not decode. Most are dropped, as
    /// before: nothing is built from them. Two are refused instead, because a
    /// security answer is built from each and neither can be asked for again:
    /// unreadable settings would leave the previous ones (or none) in every
    /// answer, and an unreadable map announcement would leave no map, or the
    /// previous arena's. A map-data packet that does not decode is a failed
    /// copy of whatever is being fetched.
    fn on_unreadable(&mut self, kind: u8, error: &str) {
        match kind {
            s2c::kind::SETTINGS | s2c::kind::MAP_FILENAME => {
                let what = if kind == s2c::kind::SETTINGS {
                    "arena settings"
                } else {
                    "map announcement"
                };
                self.refuse(format!(
                    "The zone sent its {what} in a form this client cannot read ({error})"
                ));
            }
            s2c::kind::MAP_DATA if !self.playback => {
                log::warn!("a file transfer arrived malformed ({error})");
                self.on_transfer_failed("it arrived malformed");
            }
            _ => log::debug!("bad S2C packet {kind:#04x}: {error}"),
        }
    }

    /// Ends the visit because the zone sent something the session needs and
    /// cannot use ([`SessionEvent::Refused`]). Playback only logs it.
    fn refuse(&mut self, reason: String) {
        if self.playback {
            log::warn!("{reason}; in a recording, played on");
            return;
        }
        log::error!("{reason}; leaving the zone");
        self.pending_security = None;
        self.downloads.clear();
        self.events.push_back(SessionEvent::Refused { reason });
        self.disconnect();
    }

    fn answer_security(&mut self, now_ms: u64, key: u32) {
        let settings_checksum = if self.settings_raw.is_empty() {
            0
        } else {
            checksum::settings_checksum(key, &self.settings_raw)
        };
        let tiles = self.map.as_ref().and_then(|m| m.tiles.as_ref());
        let map_checksum = tiles
            .map(|t| {
                checksum::map_checksum(key, |x, y| {
                    if (0..1024).contains(&x) && (0..1024).contains(&y) {
                        t[y as usize * 1024 + x as usize]
                    } else {
                        0
                    }
                })
            })
            // No map announced by the end of the arena entry: the zone has
            // none (see `check_must_wait`). ASSS's `GetChecksum`
            // (`mapdata.c`) then returns the key itself, which is the sum over
            // an empty map; Subspace Server .NET does not check the field.
            .unwrap_or_else(|| checksum::map_checksum(key, |_, _| 0));
        log::debug!(
            "security check {key:08x}: settings checksum {settings_checksum:08x}, \
             map checksum {map_checksum:08x}"
        );
        // The profile supplies only what depends on the client binary; everything
        // above and below it is the same for either client.
        let answer = self.cfg.client.security(SecurityChallenge {
            key,
            map_crc32: self.map.as_ref().and_then(|m| m.tiles_crc32),
        });
        // One line for every challenge, whichever profile answers it, so that a
        // live run says what the zone asked. A profile that answers in the
        // Continuum form names itself in a line of its own, so the session's
        // goes to the debug log there rather than saying it twice.
        let line = challenge_line(
            key,
            Challenge::Answered {
                continuum_form: answer.continuum.is_some(),
            },
        );
        if answer.continuum.is_some() {
            log::debug!("{line}");
        } else {
            log::info!("{line}");
        }
        let ping = (self.conn.rtt_ms() / 10).min(u16::MAX as u64) as u16;
        let stats = self.conn.stats();
        let resp = SecurityResponse {
            weapon_count: self.weapons_received,
            settings_checksum,
            exe_checksum: answer.exe_checksum,
            map_checksum,
            s2c_slow_total: 0,
            s2c_fast_total: stats.datagrams_received.min(u32::MAX as u64) as u32,
            s2c_slow_current: 0,
            s2c_fast_current: 0,
            s2c_reliable_out: 0,
            ping_last: ping,
            ping_average: ping,
            ping_low: ping,
            ping_high: ping,
            slow_frame: 0,
            continuum: answer.continuum,
        };
        self.send(&resp, true);
        self.flush(now_ms);
    }

    /// Ticks between position packets for your current ship (Continuum sends every
    /// `SendPositionDelay` ticks while playing, once a second as a spectator).
    pub fn position_interval(&self) -> u32 {
        let ship = self.me().map(|p| p.ship).unwrap_or(SPECTATOR);
        if ship == SPECTATOR {
            return 100;
        }
        self.settings
            .as_ref()
            .map(|s| s.send_position_delay().max(5) as u32)
            .unwrap_or(20)
    }

    /// Whether a regular position update is due.
    pub fn position_due(&self, now_ms: u64) -> bool {
        self.position_due_at(self.server_ticks(now_ms))
    }

    /// [`Session::position_due`] at server tick `now`: for a game that stamps its
    /// packets with the tick its simulation reached ([`Session::send_position_at`]),
    /// so that the interval is counted on the same clock as the stamps. Counted on
    /// the session clock instead, every tick the two differ by stretched or shrank
    /// the interval: a packet a tick, or half the rate, for as long as they did.
    pub fn position_due_at(&self, now: u32) -> bool {
        if self.state != State::Playing {
            return false;
        }
        // Signed, because the last stamp can be *ahead* of the clock: when two
        // packets fall in one tick `send_position` stamps the second one a tick
        // later, which a weapon fired just after a routine update does all the
        // time. Read unsigned, that one-tick lead is a difference of four
        // thousand million, so every later call says "due" and the client sends a
        // position packet per frame for the rest of the session.
        self.last_position_ticks
            .is_none_or(|t| (now.wrapping_sub(t) as i32) >= self.position_interval() as i32)
    }

    /// Marks your ship as having flashed (it warped, respawned or came out of
    /// cloak): the next position packet of a live ship carries the flash bit, and
    /// only that one.
    ///
    /// The simulation clears its flash at the start of every tick while position
    /// packets go out every `SendPositionDelay` ticks, so a flash read from the
    /// ship when a packet was built almost never reached the wire, and other
    /// players' clients glided the ship to where it had warped instead of placing
    /// it there. The original client sends its spawn packet promptly with the bit
    /// set; nullspace keeps the bit until a packet has carried it (`PlayerManager`
    /// `SendPositionPacket`, MIT). [`sim::report_tick`] calls this for what the
    /// simulation does and then sends the packet at once. The session calls it
    /// itself for what the server does to your ship (a warp, a ship reset, a new
    /// ship, entering an arena in a ship), as nullspace does in its `WarpTo`
    /// handler and in `Spawn`; the next [`sim::report_tick`] sends it.
    pub fn flash(&mut self) {
        self.flash_pending = true;
    }

    /// Whether a flash is waiting for a position packet to carry it.
    pub fn flash_pending(&self) -> bool {
        self.flash_pending
    }

    /// Sends your position (also used to fire weapons: set `pos.weapon`).
    ///
    /// A flash from [`Session::flash`] goes on this packet unless the ship is dead,
    /// in which case it waits for the first packet of a live ship. A flash already
    /// in `pos.status` is sent as given (except on a dead ship's packet).
    ///
    /// Stamped with the server clock now. A game sending a position its simulation
    /// reached at some tick uses [`Session::send_position_at`].
    pub fn send_position(&mut self, now_ms: u64, pos: &OwnPosition) {
        let tick = self.server_ticks(now_ms);
        self.send_position_at(now_ms, tick, pos);
    }

    /// [`Session::send_position`], stamped with `tick`: the server tick the
    /// position belongs to. Stamped with the time the frame sends it instead, two
    /// shots a fire delay apart could be stamped closer than that at a low frame
    /// rate, and a long frame made a ship moving at speed look as if it jumped.
    /// A stamp not newer than the last one sent goes out a tick after it, since
    /// the server drops one that isn't newer.
    pub fn send_position_at(&mut self, now_ms: u64, tick: u32, pos: &OwnPosition) {
        let mut time = tick & 0x7FFF_FFFF;
        // The server drops updates that aren't newer than the last one.
        if let Some(last) = self.last_position_ticks
            && (time.wrapping_sub(last) as i32) <= 0
        {
            time = last.wrapping_add(1);
        }
        self.last_position_ticks = Some(time);
        let (x, y) = if pos.dead { (-1, -1) } else { (pos.x, pos.y) };
        let flash_bit = oss_proto::position::status::FLASH;
        let status = if pos.dead {
            pos.status & !flash_bit
        } else if std::mem::take(&mut self.flash_pending) {
            pos.status | flash_bit
        } else {
            pos.status
        };
        let packet = C2SPosition {
            rotation: (pos.rotation % 40) as i8,
            time,
            x_speed: pos.x_speed,
            y,
            checksum: 0,
            status,
            x,
            y_speed: pos.y_speed,
            bounty: pos.bounty,
            energy: pos.energy,
            weapon: pos.weapon,
            extra: None,
        };
        // Unreliable, weapons included, as the original client sends them. A
        // reliable one that is lost is held back for its resend, and so is every
        // reliable packet after it; servers pass a late weapon on to everyone even
        // though it is older than the last position, so other players saw the ship
        // thrown back to where it fired from and then forward again.
        self.send(&packet, false);
        self.flush(now_ms);
    }

    /// Sends a chat message. `target` is the player id for private messages.
    pub fn send_chat(&mut self, kind: u8, target: i16, text: &str) {
        self.send_chat_with_sound(kind, target, text, 0);
    }

    /// Sends a chat message that carries a sound for everyone who receives it (0
    /// for none; see [`SessionEvent::Chat`]).
    pub fn send_chat_with_sound(&mut self, kind: u8, target: i16, text: &str, sound: u8) {
        let body = ChatBody {
            kind,
            sound,
            pid: target,
            text: text.as_bytes().to_vec(),
        };
        self.send(&c2s::C2SChat(body), true);
    }

    /// Asks the server to place a brick at tile (x, y) (C2S `0x1C`).
    pub fn send_brick(&mut self, x: i16, y: i16) {
        self.send(&c2s::DropBrick { x, y }, true);
    }

    /// Reports that you picked up the green on tile (x, y) (C2S `0x07`). Reliable
    /// when the arena's `TakePrizeReliable` says so.
    pub fn send_take_green(&mut self, now_ms: u64, x: u16, y: u16, prize: i32) {
        let reliable = self
            .settings()
            .is_some_and(|cs| cs.take_prize_reliable() != 0);
        let time = self.server_ticks(now_ms);
        self.send(
            &c2s::TakeGreen {
                time,
                x: x.min(i16::MAX as u16) as i16,
                y: y.min(i16::MAX as u16) as i16,
                prize: prize.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            },
            reliable,
        );
    }

    /// Asks to pick up (or claim) flag `id` (C2S `0x13`).
    pub fn pickup_flag(&mut self, id: u16) {
        self.send(&c2s::PickupFlag { flag_id: id as i16 }, true);
    }

    /// Drops every flag you carry (C2S `0x15`).
    pub fn drop_flags(&mut self) {
        self.send(&c2s::DropFlags {}, true);
    }

    /// Attaches to `pid` as a turret, or detaches with -1 (C2S `0x10`).
    pub fn attach(&mut self, pid: i16) {
        self.send(&c2s::AttachTo { pid }, true);
    }

    /// Detaches everyone attached to you (C2S `0x14`).
    pub fn detach_turrets(&mut self) {
        self.send(&c2s::TurretKickoff {}, true);
    }

    /// Asks to pick up ball `id` (C2S `0x20`); `time` is the ball's last update time.
    pub fn pickup_ball(&mut self, id: u8, time: u32) {
        self.send(&c2s::PickupBall { ball_id: id, time }, true);
    }

    /// Shoots the ball you carry (C2S `0x1F`): pixels and pixels per 10 s.
    pub fn shoot_ball(&mut self, now_ms: u64, id: u8, pos: (i16, i16), vel: (i16, i16)) {
        let pid = self.pid().unwrap_or(-1);
        let time = self.server_ticks(now_ms);
        self.send(
            &c2s::ShootBall {
                ball_id: id,
                x: pos.0,
                y: pos.1,
                x_speed: vel.0,
                y_speed: vel.1,
                pid,
                time,
            },
            true,
        );
    }

    /// Reports ball `id` entering a goal at tile (x, y) (C2S `0x21`).
    pub fn goal(&mut self, id: u8, x: i16, y: i16) {
        self.send(&c2s::Goal { ball_id: id, x, y }, true);
    }

    /// Reports that your crown timer ran out (C2S `0x1E`).
    pub fn crown_expired(&mut self) {
        self.send(&c2s::KothExpired {}, true);
    }

    /// Asks for player `pid`'s extra data while spectating them (C2S `0x08`); -1
    /// stops.
    pub fn spectate(&mut self, pid: i16) {
        self.send(&c2s::SpecRequest { pid }, true);
    }

    /// Reports your death (C2S `0x05`).
    pub fn send_death(&mut self, killer: i16, bounty: u16) {
        self.send(
            &c2s::Death {
                killer,
                bounty: bounty.min(i16::MAX as u16) as i16,
            },
            true,
        );
    }

    pub fn set_ship(&mut self, ship: u8) {
        self.send(
            &SetShip {
                ship: ship.min(SPECTATOR),
            },
            true,
        );
    }

    pub fn set_freq(&mut self, freq: i16) {
        self.send(&SetFreq { freq }, true);
    }
}

/// A position stamp this many ticks or more ahead of the clock is a bad one and is
/// dropped (3 s; the original client's figure).
const FUTURE_STAMP: i32 = 300;

/// A report older than the last one by more than this many ticks replaces it
/// rather than being dropped as out of order (the original client's figure).
const STAMP_RESYNC: i32 = 999;

/// Extends a 16-bit server timestamp to the full tick count nearest `now`.
fn extend_ticks(now: u32, low: u16) -> u32 {
    extend_stamp(now, low as u32, 16)
}

/// Extends the low `bits` bits of a server timestamp to the full tick count
/// nearest `now`. Batched positions carry only 10 bits. The original client
/// puts those in `now`'s own 1024-tick block, so a report sent just before a
/// block boundary and arriving just after it lands a block in the future and is
/// thrown away; the nearest block keeps it.
fn extend_stamp(now: u32, low: u32, bits: u32) -> u32 {
    let span = 1u32 << bits;
    let candidate = (now & !(span - 1)) | (low & (span - 1));
    let diff = candidate.wrapping_sub(now) as i32;
    let half = (span / 2) as i32;
    if diff > half {
        candidate.wrapping_sub(span)
    } else if diff < -half {
        candidate.wrapping_add(span)
    } else {
        candidate
    }
}

/// Where an S2C `0x3B` points: the zone's address and the arena to enter there
/// (`None` for any public arena). `None` when there is no address to go to.
///
/// **The address is the four bytes reversed**, `d c b a` on the wire for
/// `a.b.c.d`: the dotted address read as a big-endian number and written
/// little-endian. That is what Subspace Server .NET sends
/// (`Packets/Game/S2C_Redirect.cs` with `Modules/Redirect.cs` `TryGetIPv4`),
/// and what a live zone was seen to send, checked against the address the
/// directory servers list for the zone it pointed at. It is also the order the
/// login packet's own server address goes out in (see `udp.rs`). ASSS 1.4.4's
/// `core/redirect.c` writes `s_addr` instead, which is network order, the other
/// way round; the live zone settles it.
///
/// The arena follows the arena-entry packet's types: a name when one is sent, a
/// public arena's number when the type is one (0 and up), otherwise any public
/// arena.
fn redirect_target(r: &s2c::Redirect) -> Option<(std::net::SocketAddrV4, Option<String>)> {
    let [d, c, b, a] = r.ip;
    let ip = std::net::Ipv4Addr::new(a, b, c, d);
    if ip.is_unspecified() || r.port == 0 {
        return None;
    }
    let name = fixed_to_string(r.arena.as_bytes());
    let arena = if !name.is_empty() {
        Some(name)
    } else if r.arena_type >= 0 {
        Some(r.arena_type.to_string())
    } else {
        None
    };
    Some((std::net::SocketAddrV4::new(ip, r.port), arena))
}

fn fixed_to_string(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim_end().to_string()
}

/// A screen size as the arena login carries it: a signed 16-bit field, so held to
/// 1..=32767. Cast as it was, a width over 32767 went out negative, and a window
/// narrower than the pixel scale as 0.
fn reported_size(v: u16) -> i16 {
    v.clamp(1, i16::MAX as u16) as i16
}

/// How Continuum encodes a `?go` argument: nothing is any public arena, digits are
/// that public arena's number in the type field, anything else is a named arena
/// (nullspace `ChatController::HandleInputCommands`).
fn arena_target(arena: &str) -> (i16, FixedStr<16>) {
    if arena.is_empty() {
        (c2s::arena_type::ANY_PUBLIC, FixedStr::default())
    } else if let Ok(n) = arena.parse::<u16>() {
        (n.min(i16::MAX as u16) as i16, FixedStr::default())
    } else {
        (c2s::arena_type::NAMED, FixedStr::new(arena.as_bytes()))
    }
}

/// The era a login is sent under: the one the connection's mechanism declares,
/// when the session knows its mechanism, and otherwise the one its cipher's kind
/// implies.
///
/// The mechanism comes first because it is the one that knows: a cipher from
/// outside oss-core reports [`CipherKind::Other`], which says nothing, while its
/// mechanism declares an era like any other.
pub(crate) fn login_era(
    mechanism: Option<&security::MechanismInUse>,
    cipher: Option<CipherKind>,
) -> Option<Era> {
    mechanism
        .and_then(security::MechanismInUse::era)
        .or_else(|| era_of_cipher(cipher))
}

/// The era a built-in cipher's kind implies, for a session that does not know
/// its mechanism. `None` means "cannot tell": [`CipherKind`] is
/// `#[non_exhaustive]` and [`CipherKind::Other`] is the `Cipher` trait's default.
pub(crate) fn era_of_cipher(cipher: Option<CipherKind>) -> Option<Era> {
    match cipher? {
        // A VIE handshake that ended unencrypted is still the VIE module as far as
        // the zone is concerned.
        CipherKind::Vie | CipherKind::None => Some(Era::SubSpace),
        CipherKind::OpenSec => Some(Era::Modern),
        CipherKind::Continuum => Some(Era::Continuum),
        _ => None,
    }
}

/// Whether a login form and the era of the connection it will be sent under
/// disagree, and what to say about it.
///
/// A zone picks the login form it expects from the **encryption**, not from the
/// packet's type byte — ASSS `core.c`'s `PLogin` is registered for both `0x09` and
/// `0x24` and checks the length against `p->type`, which `net.c` takes from the
/// encryption module. oss-server does the same: its transport classifies a connection
/// from the conn-init byte and `modules/core.rs` then holds a VIE client to
/// [`Login::VIE_LEN`] and a Continuum one to `Login::CONT_LEN`.
///
/// `None` for the era means "cannot tell", which is not the same as agreement: the
/// check is then off rather than failing. A mechanism that declares its era
/// ([`Session::with_negotiation`]) is never in that position.
pub(crate) fn login_form_mismatch(era: Option<Era>, continuum_form: bool) -> Option<&'static str> {
    match (era?, continuum_form) {
        // An OpenSec client hello is a `00 01` packet, which oss-server classifies as
        // a VIE client, so the modern era wants the SubSpace form too.
        (Era::SubSpace | Era::Modern, true) => {
            Some("Continuum login form on a connection that is not Continuum-encrypted")
        }
        (Era::Continuum, false) => Some("SubSpace login form on a Continuum-encrypted connection"),
        _ => None,
    }
}

/// Whether a login answer lets the player in. The three codes ASSS moves forward
/// on (`AUTH_IS_OK` in its `core.h`): a plain yes, a yes with no scores kept,
/// and a yes to watching only.
fn login_succeeded(code: u8) -> bool {
    matches!(
        code,
        login_code::OK | login_code::NO_SCORES | login_code::SPEC_ONLY
    )
}

/// Whether a login answer lets the player in and, if so, whether the zone
/// wants its registration form: `Some(form)` for in, `None` for refused.
///
/// The form is asked for by the reply's demographics byte. One code means two
/// things depending on the server, and this is where the two are told apart:
///
/// - **ASSS** sends `0x10` ([`login_code::NO_NAME`], `AUTH_NONAME` in `core.h`)
///   as a refusal, and from one place only: a login whose name is blank
///   (`core.c`, `PLogin`).
/// - **Subspace Server .NET** sends `0x10` (`AuthCode.AskDemographics`,
///   `IAuth.cs`) as a *success*, with the demographics byte set, when its
///   billing server wants the form (`BillingUdp.cs`). Its own login counts it
///   as OK.
///
/// So a `0x10` answering a login that carried a name cannot be ASSS's refusal,
/// and is read as .NET's yes-with-a-form. Read the other way, as it was, such
/// a .NET zone refused this client while letting every other one in. The byte
/// is not trusted to decide it: ASSS's refusal leaves it uninitialised
/// (`fail_login_with` fills only the code).
fn login_admits(code: u8, demo_data: u8, name_blank: bool) -> Option<bool> {
    if login_succeeded(code) {
        Some(demo_data != 0)
    } else if code == login_code::NO_NAME && !name_blank {
        Some(true)
    } else {
        None
    }
}

/// What a refusal code means, for the player, and whether trying again could
/// help.
///
/// Each one was checked against what ASSS means by it (its `core.h` names and
/// its `get_auth_code_msg`), and against what zones are seen to do with it. The
/// old labels were the codes' names in lower case -- "server busy" -- and that
/// one is what a billed zone answers when it has **locked a name out** after
/// repeated wrong passwords. A player told only "busy" tries again, which is
/// how a lockout of minutes became one of hours on 2026-11-17. So the wording
/// says what to do, and where trying again cannot help or can make it worse, it
/// says that first.
fn login_message(code: u8) -> &'static str {
    match code {
        // Reached only when the zone answers "unknown name" a second time, to a
        // login that already asked it to create the name: the first one is an
        // offer, `SessionEvent::NewUserRequired`.
        login_code::NEW_USER => {
            "The zone would not create an account with this name. Try another name, \
             or ask the zone's staff how to register one."
        }
        login_code::BAD_PASSWORD => {
            "Wrong password for this name. Check it before trying again: many zones \
             lock a name out after a few wrong tries."
        }
        login_code::FULL => "The zone is full. Try again later.",
        login_code::LOCKED => {
            "This name or this computer is banned from the zone. Trying again will not help."
        }
        login_code::NO_PERMISSION | login_code::NO_PERMISSION2 => {
            "The zone does not let this name in. Trying again will not help."
        }
        login_code::TOO_MANY_POINTS => {
            "This name has too many points for this zone. Trying again will not help."
        }
        login_code::TOO_SLOW => "The zone found the connection too slow. Try again later.",
        login_code::NO_NEW_CONNECTIONS => {
            "The zone is not accepting new players right now. Try again later."
        }
        login_code::BAD_NAME => {
            "The zone does not accept this name. Choose another; the same one will be \
             refused again."
        }
        login_code::OFFENSIVE_NAME => "The zone refused this name as offensive. Choose another.",
        login_code::SERVER_BUSY => {
            "The zone refused the login as busy. Billed zones also answer this way when \
             they have locked a name out after wrong passwords, so wait a while before \
             trying again: retrying can extend a lockout."
        }
        login_code::TOO_LOW_USAGE => "This name has not played long enough to enter this zone.",
        // Only for a blank name: with a name, `0x10` is a yes (`login_admits`).
        login_code::NO_NAME => "The zone received no name. Enter a name and try again.",
        login_code::TOO_MANY_DEMO | login_code::NO_DEMO => {
            "The zone does not admit this kind of client. Trying again will not help."
        }
        login_code::CUSTOM_TEXT => {
            "The zone refused the login and sent no reason. Wait before trying again."
        }
        _ => "The zone refused the login, with a code this client does not know.",
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::SessionConfig;

    /// This is the config handed to a [`Session`], so of all of them it is the one
    /// most likely to be logged while someone works out why a connection failed.
    #[test]
    fn the_session_config_cannot_print_its_password() {
        let cfg = SessionConfig {
            name: "Ace".into(),
            password: "hunter2-in-the-clear".into(),
            ..Default::default()
        };
        let shown = format!("{cfg:?}");
        assert!(!shown.contains("hunter2"), "printed it: {shown}");
        assert!(shown.contains("<redacted>"), "and says so: {shown}");
        assert!(shown.contains("Ace"), "the rest is still readable: {shown}");
    }
}

/// Where a security challenge has got to, for its log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Challenge {
    /// Held until the session has what every answer checksums.
    Waiting(&'static str),
    /// Answered, in the SubSpace form or the longer Continuum one.
    Answered { continuum_form: bool },
}

/// The log line for a security challenge: its key, and what was done about it.
///
/// It names the checksums an answer carries and never their values. The key
/// is the zone's, sent in the challenge, and is what ties this line to the
/// zone's own record of the check.
fn challenge_line(key: u32, state: Challenge) -> String {
    match state {
        Challenge::Waiting(what) => {
            format!("security challenge {key:08x}: waiting for {what} before answering")
        }
        Challenge::Answered {
            continuum_form: false,
        } => format!(
            "security challenge {key:08x}: answered as subspace (settings, map and executable checksums)"
        ),
        Challenge::Answered {
            continuum_form: true,
        } => format!(
            "security challenge {key:08x}: answered in the continuum form (settings, map and executable checksums, and the continuum fields)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Who rides whom is known from the list of players on arriving and kept up
    /// with everything that ends a ride, said by the zone or not: a game that
    /// starts later, once the map is in, must not begin with a ride that is over.
    #[test]
    fn who_rides_whom_is_kept_up() {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        s.pid = Some(4);
        let mut list = Vec::new();
        for (pid, attached_to) in [(5, 7), (6, 7), (7, -1), (8, 9), (9, -1)] {
            oss_proto::common::PlayerData {
                pid,
                attached_to,
                ..Default::default()
            }
            .write(&mut list);
        }
        let of = |s: &Session| [5, 6, 7, 8, 9].map(|p| s.player(p).map_or(-9, |p| p.attached_to));
        let mut after = |packet: &[u8]| {
            s.handle_packet(0, &list);
            assert_eq!(of(&s), [7, 7, -1, 9, -1]);
            s.handle_packet(0, packet);
            of(&s)
        };
        use s2c::kind;
        assert_eq!(after(&[kind::TURRET, 5, 0, 9, 0]), [9, 7, -1, 9, -1]);
        assert_eq!(after(&[kind::TURRET, 5, 0, 0xFF, 0xFF]), [-1, 7, -1, 9, -1]);
        assert_eq!(after(&[kind::TURRET_KICKOFF, 7, 0]), [-1, -1, -1, 9, -1]);
        assert_eq!(after(&[kind::PLAYER_LEAVING, 7, 0]), [-1, -1, -9, 9, -1]);
        let died = |pid| [kind::KILL, 0, 9, 0, pid, 0, 0, 0, 0, 0];
        assert_eq!(after(&died(5)), [-1, 7, -1, 9, -1]);
        assert_eq!(after(&died(7)), [-1, -1, -1, 9, -1]);
        assert_eq!(
            after(&[kind::FREQ_CHANGE, 7, 0, 3, 0, 0xFF]),
            [-1, -1, -1, 9, -1]
        );
        assert_eq!(
            after(&[kind::SHIP_CHANGE, 2, 8, 0, 0, 0]),
            [7, 7, -1, -1, -1]
        );
        s.events.clear();
        s.handle_packet(0, &[kind::TURRET, 0xFF, 0xFF]);
        assert!(matches!(
            s.events.front(),
            Some(SessionEvent::TakenOffHost { pid: 4 })
        ));
    }

    /// This thread's log lines while `f` runs, for the tests that check what is
    /// logged. Other threads' lines are dropped, so tests running alongside do
    /// not show up in each other's captures.
    fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<(log::Level, String)>) {
        use std::cell::RefCell;
        thread_local! {
            static LINES: RefCell<Option<Vec<(log::Level, String)>>> = const { RefCell::new(None) };
        }
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, r: &log::Record) {
                LINES.with(|l| {
                    if let Some(v) = l.borrow_mut().as_mut() {
                        v.push((r.level(), r.args().to_string()));
                    }
                });
            }
            fn flush(&self) {}
        }
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            if log::set_logger(&Capture).is_ok() {
                log::set_max_level(log::LevelFilter::Trace);
            }
        });
        LINES.with(|l| *l.borrow_mut() = Some(Vec::new()));
        let out = f();
        (
            out,
            LINES.with(|l| l.borrow_mut().take().unwrap_or_default()),
        )
    }

    fn info(lines: &[(log::Level, String)]) -> Vec<&str> {
        lines
            .iter()
            .filter(|(level, _)| *level == log::Level::Info)
            .map(|(_, line)| line.as_str())
            .collect()
    }

    fn challenge(key: u32) -> s2c::Security {
        s2c::Security {
            green_seed: 1,
            door_seed: 2,
            timestamp: 3,
            key,
        }
    }

    /// A challenge answered on a SubSpace connection left no line in the log,
    /// so "no challenge" could not be told from "answered quietly". Every one
    /// now says its key and what became of it -- held, then answered -- and
    /// never what the answer was.
    #[test]
    fn every_security_challenge_is_logged_without_its_answer() {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        let (_, lines) = logged(|| s.on_security(0, &challenge(0)));
        assert_eq!(info(&lines), Vec::<&str>::new(), "seeds only: no challenge");

        let (_, lines) = logged(|| s.on_security(0, &challenge(0x1234_5678)));
        assert_eq!(
            info(&lines),
            ["security challenge 12345678: waiting for the arena's settings before answering"]
        );

        // The settings arrive and the arena entry ends with no map: answered.
        s.settings_raw = vec![7; 1428];
        s.entering_done = true;
        let (_, lines) = logged(|| s.answer_held_check());
        assert_eq!(
            info(&lines),
            [
                "security challenge 12345678: answered as subspace (settings, map and executable checksums)"
            ]
        );

        let key = 0x0bad_cafe;
        let (_, lines) = logged(|| s.on_security(10, &challenge(key)));
        assert_eq!(
            info(&lines),
            [
                "security challenge 0badcafe: answered as subspace (settings, map and executable checksums)"
            ]
        );
        // The settings checksum is the answer value to look for. The map one is
        // not, here: with no map it is the key itself, which the line does name.
        let settings = format!("{:08x}", checksum::settings_checksum(key, &s.settings_raw));
        assert_ne!(settings, format!("{key:08x}"));
        for line in info(&lines) {
            assert!(!line.contains(&settings), "no answer value at INFO: {line}");
        }
    }

    /// A profile that answers in the Continuum form names itself in a line of
    /// its own, so the session does not say it a second time at INFO.
    #[test]
    fn a_continuum_form_answer_is_not_logged_twice() {
        #[derive(Debug)]
        struct LongForm;
        impl ClientProfile for LongForm {
            fn login(&self) -> LoginForm {
                LoginForm::vie()
            }
            fn security(&self, _: SecurityChallenge) -> SecurityAnswer {
                SecurityAnswer {
                    exe_checksum: 0,
                    continuum: Some((0, None)),
                }
            }
        }
        let mut s = Session::new(
            SessionConfig {
                client: std::sync::Arc::new(LongForm),
                ..SessionConfig::default()
            },
            0,
            1,
        );
        s.settings_raw = vec![7; 1428];
        s.entering_done = true;
        let (_, lines) = logged(|| s.on_security(0, &challenge(0x0000_0042)));
        assert_eq!(info(&lines), Vec::<&str>::new());
        assert!(
            lines.iter().any(|(_, l)| l
                .starts_with("security challenge 00000042: answered in the continuum form")),
            "at debug: {lines:?}"
        );
    }

    #[test]
    fn tracks_server_silence() {
        let mut s = Session::new(SessionConfig::default(), 1_000, 1);
        assert_eq!(s.ms_since_data(1_500), 500);
        s.handle_datagram(1_600, &[0, 0]);
        assert_eq!(s.ms_since_data(1_650), 50);
    }

    /// In playback the server is heard only in its own packets: the recorder's
    /// positions and the replay's notes do not end a silence.
    #[test]
    fn playback_hears_the_server_only_in_its_packets() {
        use oss_formats::replay::{Record, RecordKind};
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        let server = Record {
            kind: RecordKind::ServerPacket,
            time_ms: 1_000,
            data: vec![0x00, 0x00],
        };
        s.feed(1_000, &server);
        assert_eq!(s.ms_since_data(1_000), 0);
        let mine = Record {
            kind: RecordKind::ClientPacket,
            time_ms: 2_000,
            data: vec![0x03, 0x00],
        };
        s.feed(2_000, &mine);
        s.feed(2_500, &Record::meta(2_500, "note", "x"));
        assert_eq!(
            s.ms_since_data(3_000),
            2_000,
            "silent since the server's packet"
        );
        s.feed(3_000, &server);
        assert_eq!(s.ms_since_data(3_100), 100);
    }

    #[test]
    fn extends_small_timestamps() {
        assert_eq!(extend_ticks(0x0001_0005, 0x0003), 0x0001_0003);
        assert_eq!(extend_ticks(0x0001_0005, 0xFFF0), 0x0000_FFF0);
        assert_eq!(extend_ticks(0x0001_FFF0, 0x0005), 0x0002_0005);
    }

    #[test]
    fn names_trim_padding() {
        assert_eq!(fixed_to_string(b"Bob\0\0\0"), "Bob");
        assert_eq!(fixed_to_string(b"Alice   "), "Alice");
    }

    /// A weapon packet stamps the next tick when it shares a tick with the update
    /// before it, which leaves the last stamp ahead of the clock. The next regular
    /// update must still wait its turn instead of every call reporting "due".
    #[test]
    fn a_weapon_packet_does_not_start_a_position_flood() {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        s.players.insert(
            7,
            Player {
                pid: 7,
                name: "me".into(),
                squad: String::new(),
                ship: 0,
                freq: 0,
                kill_points: 0,
                flag_points: 0,
                wins: 0,
                losses: 0,
                flags: 0,
                attached_to: -1,
                position: None,
            },
        );
        s.pid = Some(7);
        let interval = s.position_interval();
        assert!(interval >= 5);
        let now = 10_000;
        let tick = s.server_ticks(now);
        // A routine update, then a weapon in the same tick: the weapon is stamped
        // one tick past the clock.
        s.send_position(now, &OwnPosition::default());
        s.send_position(now, &OwnPosition::default());
        assert_eq!(s.last_position_ticks, Some(tick.wrapping_add(1)));
        assert!(!s.position_due(now), "due again in the same tick");
        // Still not due a few ticks later, and due once the interval has passed.
        let ms = |ticks: u32| now + u64::from(ticks) * 10;
        assert!(!s.position_due(ms(interval - 1)));
        assert!(s.position_due(ms(interval + 2)));
    }

    fn player(pid: i16) -> Player {
        Player {
            pid,
            name: format!("p{pid}"),
            squad: String::new(),
            ship: 0,
            freq: 0,
            kill_points: 0,
            flag_points: 0,
            wins: 0,
            losses: 0,
            flags: 0,
            attached_to: -1,
            position: None,
        }
    }

    /// Positions that carry a weapon go out unreliably like the rest, as the
    /// original client sends them. A lost reliable one was held back for its
    /// resend (and held back every reliable packet behind it), and the server
    /// still passed it on, so other players saw the ship thrown back to where it
    /// had fired from.
    #[test]
    fn weapon_positions_are_sent_unreliably() {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        s.players.insert(7, player(7));
        s.pid = Some(7);
        let mut w = WeaponInfo::default();
        w.set_kind(oss_proto::position::weapon_type::BULLET);
        s.send_position(
            10_000,
            &OwnPosition {
                weapon: w,
                ..Default::default()
            },
        );
        assert_eq!(s.connection().queued_reliable(), 0);
    }

    /// A small position packet for `pid` stamped `time` (low 16 bits).
    fn small_position(pid: u8, time: u16, x: i16) -> Vec<u8> {
        let mut b = Vec::new();
        oss_proto::S2CPosition {
            time,
            x,
            y: 8000,
            player_id: pid,
            c2s_latency: 4,
            ..Default::default()
        }
        .encode(&mut b);
        b
    }

    fn moved_pid(s: &mut Session, pid: i16) -> bool {
        let mut any = false;
        while let Some(e) = s.poll_event() {
            any |= matches!(e, SessionEvent::PlayerMoved(p, _) if p == pid);
        }
        any
    }

    fn moved(s: &mut Session) -> bool {
        let mut any = false;
        while let Some(e) = s.poll_event() {
            any |= matches!(e, SessionEvent::PlayerMoved(3, _));
        }
        any
    }

    /// The original client's two stamp checks. A stamp three seconds or more
    /// ahead of the clock is thrown away; and if a bad stamp is held anyway (the
    /// clock itself moved back), the next good report is far from it and replaces
    /// it, where it used to be refused as out of order -- and every report after
    /// it, for as long as the bad stamp stayed ahead: the ship froze.
    #[test]
    fn a_bad_position_stamp_cannot_freeze_a_player() {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        s.players.insert(3, player(3));
        let now_ms = 2_000_000;
        let now = s.server_ticks(now_ms);
        // Far in the future: dropped.
        s.handle_packet(now_ms, &small_position(3, (now + 500) as u16, 100));
        assert!(!moved(&mut s));
        assert!(s.player(3).unwrap().position.is_none());
        // A good one is taken, latency byte and all.
        s.handle_packet(now_ms, &small_position(3, (now - 5) as u16, 200));
        assert!(moved(&mut s));
        let p = s.player(3).unwrap().position.unwrap();
        assert_eq!((p.x, p.server_ticks, p.c2s_latency), (200, now - 5, 4));
        // Slightly older than that: out of order, dropped.
        s.handle_packet(now_ms, &small_position(3, (now - 8) as u16, 300));
        assert!(!moved(&mut s));
        // A stamp held from before the clock moved back by 20 s...
        s.players.get_mut(&3).unwrap().position = Some(RemotePosition {
            server_ticks: now + 2_000,
            ..p
        });
        // ...gives way to the next good report.
        s.handle_packet(now_ms, &small_position(3, now as u16, 400));
        assert!(moved(&mut s));
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 400);
    }

    /// Playing back, the recording's clock is only what was noted when recording
    /// started, often before the time sync and thousands of ticks off the
    /// server's: a stamp "ahead" of it is not a bad one, and is kept.
    #[test]
    fn playback_keeps_positions_stamped_ahead_of_the_recordings_clock() {
        let mut s = Session::playback(SessionConfig::default(), 0);
        s.players.insert(3, player(3));
        let rec = |kind, data: Vec<u8>| oss_formats::replay::Record {
            kind,
            time_ms: 0,
            data,
        };
        s.feed(
            0,
            &rec(
                oss_formats::replay::RecordKind::Meta,
                b"server_ticks=500000".to_vec(),
            ),
        );
        let now = s.server_ticks(0);
        assert_eq!(now, 500_000);
        s.feed(
            0,
            &rec(
                oss_formats::replay::RecordKind::ServerPacket,
                small_position(3, (now + 2_000) as u16, 100),
            ),
        );
        assert!(moved(&mut s));
    }

    fn motion(time: u32, x: u16, x_speed: i16, rotation: u8) -> oss_proto::common::PackedMotion {
        oss_proto::common::PackedMotion {
            rotation,
            time: (time & 0x3FF) as u16,
            x,
            y: 5000,
            x_speed,
            y_speed: -1234,
        }
    }

    fn batched_small(entries: &[(u8, oss_proto::common::PackedMotion)]) -> Vec<u8> {
        let mut b = Vec::new();
        s2c::BatchedSmallPositions {
            entries: entries
                .iter()
                .map(|&(pid, motion)| oss_proto::common::SmallBatchedPosition { pid, motion })
                .collect(),
        }
        .encode(&mut b);
        b
    }

    fn batched_large(pid: u16, status: u8, motion: oss_proto::common::PackedMotion) -> Vec<u8> {
        let mut b = Vec::new();
        s2c::BatchedLargePositions {
            entries: vec![oss_proto::common::LargeBatchedPosition {
                pid,
                status,
                motion,
            }],
        }
        .encode(&mut b);
        b
    }

    /// A session playing, with players 3 and 4 known, at a moment whose clock sits
    /// just past a 1024-tick boundary.
    fn batch_session() -> (Session, u64, u32) {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        s.players.insert(3, player(3));
        s.players.insert(4, player(4));
        let now_ms = 2_048_040;
        let now = s.server_ticks(now_ms);
        assert_eq!(
            now & 0x3FF,
            4,
            "the clock is 4 ticks into its 1024-tick block"
        );
        (s, now_ms, now)
    }

    /// Zones send most of a Continuum player's movement as batched positions, with
    /// a full report only about once a second. Dropping them left that player
    /// coasting for a second at a time and then corrected by tens of pixels, again
    /// and again. Each entry moves its player; the 10-bit stamp is placed in the
    /// block nearest the clock, so a report sent just before a block boundary is
    /// not read as one from a block ahead; and since the stamp is the sender's own
    /// time there is no latency byte to add.
    #[test]
    fn batched_small_positions_move_each_player() {
        let (mut s, now_ms, now) = batch_session();
        let earlier = now - 10;
        s.handle_packet(
            now_ms,
            &batched_small(&[
                (3, motion(earlier, 700, 2900, 37)),
                (4, motion(now - 2, 900, -2900, 41)),
            ]),
        );
        let mut moved_pids = Vec::new();
        while let Some(e) = s.poll_event() {
            if let SessionEvent::PlayerMoved(pid, _) = e {
                moved_pids.push(pid);
            }
        }
        assert_eq!(moved_pids, vec![3, 4]);
        let p = s.player(3).unwrap().position.unwrap();
        assert_eq!(
            (p.x, p.y, p.x_speed, p.y_speed, p.rotation),
            (700, 5000, 2900, -1234, 37)
        );
        assert_eq!(p.server_ticks, earlier, "from the block before the clock's");
        assert_eq!(p.c2s_latency, 0);
        assert_eq!(p.weapon, None);
        // Rotation is six bits on the wire; anything past 39 wraps as it does for
        // a full report.
        assert_eq!(s.player(4).unwrap().position.unwrap().rotation, 1);
    }

    /// The same two stamp checks as for full reports: three seconds or more ahead
    /// is dropped, slightly older than the last is dropped, and far older than a
    /// held bad stamp replaces it.
    #[test]
    fn batched_positions_get_the_stamp_checks() {
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now + 400, 100, 0, 0))]));
        assert!(!moved(&mut s), "400 ticks ahead");
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 5, 200, 0, 0))]));
        assert!(moved(&mut s));
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 8, 300, 0, 0))]));
        assert!(!moved(&mut s), "older than the last");
        let p = s.player(3).unwrap().position.unwrap();
        s.players.get_mut(&3).unwrap().position = Some(RemotePosition {
            server_ticks: now + 2_000,
            ..p
        });
        s.handle_packet(now_ms, &batched_large(3, 0, motion(now, 400, 0, 0)));
        assert!(moved(&mut s), "a held bad stamp gives way");
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 400);
    }

    /// Batched entries don't carry bounty or energy: those stay as the last full
    /// report left them. A large entry carries status bits 0-5 and keeps 6-7; a
    /// small one means status 0, since servers send one only then, so a cloak or
    /// warp flash from the last full report is not carried on.
    #[test]
    fn batched_positions_keep_bounty_and_energy_and_take_status_from_the_entry() {
        use oss_proto::position::status;
        let (mut s, now_ms, now) = batch_session();
        let mut full = Vec::new();
        oss_proto::S2CPosition {
            time: (now - 40) as u16,
            x: 50,
            y: 60,
            bounty: 77,
            player_id: 3,
            status: status::FLASH | status::CLOAK | status::UFO | 0x80,
            tail: oss_proto::PositionTail::Energy(900),
            ..Default::default()
        }
        .encode(&mut full);
        s.handle_packet(now_ms, &full);
        assert!(moved(&mut s));

        s.handle_packet(
            now_ms,
            &batched_large(
                3,
                status::FLASH | status::SAFEZONE,
                motion(now - 30, 80, 0, 0),
            ),
        );
        assert!(moved(&mut s));
        let p = s.player(3).unwrap().position.unwrap();
        assert_eq!(
            p.status,
            status::FLASH | status::SAFEZONE | status::UFO | 0x80
        );
        assert_eq!((p.x, p.bounty, p.energy), (80, 77, Some(900)));

        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 20, 70, 0, 0))]));
        assert!(moved(&mut s));
        let p = s.player(3).unwrap().position.unwrap();
        assert_eq!(
            p.status, 0,
            "neither the flash nor the safe zone carries on"
        );
        assert_eq!((p.x, p.bounty, p.energy), (70, 77, Some(900)));
    }

    /// A small entry means status 0: servers send one only then, so stealth and
    /// cloak turned off since the last full report show as off at once.
    #[test]
    fn a_small_batched_entry_means_status_0() {
        use oss_proto::position::status;
        let (mut s, now_ms, now) = batch_session();
        let mut full = Vec::new();
        oss_proto::S2CPosition {
            time: (now - 30) as u16,
            x: 50,
            player_id: 3,
            status: status::STEALTH | status::CLOAK | status::SAFEZONE | status::FLASH,
            ..Default::default()
        }
        .encode(&mut full);
        s.handle_packet(now_ms, &full);
        assert!(moved(&mut s));
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 20, 70, 0, 0))]));
        assert!(moved(&mut s));
        assert_eq!(s.player(3).unwrap().position.unwrap().status, 0);
    }

    /// The first report of a player can be a batched one: nothing to keep, so
    /// bounty 0 and no energy until a full report says.
    #[test]
    fn a_first_batched_entry_has_nothing_to_keep() {
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &batched_large(4, 0x02, motion(now, 90, 0, 0)));
        assert!(moved_pid(&mut s, 4));
        let p = s.player(4).unwrap().position.unwrap();
        assert_eq!((p.x, p.status, p.bounty, p.energy), (90, 0x02, 0, None));
    }

    /// A large entry's player id has 10 bits.
    #[test]
    fn a_large_batched_entry_reaches_a_player_id_past_255() {
        let (mut s, now_ms, now) = batch_session();
        s.players.insert(300, player(300));
        s.handle_packet(now_ms, &batched_large(300, 0, motion(now, 33, 0, 0)));
        assert!(moved_pid(&mut s, 300));
        assert_eq!(s.player(300).unwrap().position.unwrap().x, 33);
    }

    /// Near the end of a 1024-tick block, a stamp a few ticks ahead of the clock
    /// belongs to the next block; and the future limit is 300 ticks exactly.
    #[test]
    fn batched_stamps_reach_into_the_next_block_up_to_the_future_limit() {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        s.players.insert(3, player(3));
        let now_ms = 20_490_200;
        let now = s.server_ticks(now_ms);
        assert_eq!(now & 0x3FF, 1020);
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now + 10, 10, 0, 0))]));
        assert!(moved(&mut s));
        assert_eq!(
            s.player(3).unwrap().position.unwrap().server_ticks,
            now + 10
        );
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now + 300, 20, 0, 0))]));
        assert!(!moved(&mut s), "300 ahead is dropped");
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now + 299, 30, 0, 0))]));
        assert!(moved(&mut s), "299 ahead is kept");
    }

    /// Full reports and batched entries for one player arrive mixed together. A
    /// full report's stamp is when the server passed it on, a batched entry's when
    /// the sender sent it, so they are compared by when each was sent: the newer
    /// one stands, and an older one of either kind never overwrites it.
    #[test]
    fn batched_and_full_reports_interleave_by_stamp() {
        let (mut s, now_ms, now) = batch_session();
        // Passed on at now-20 after 4 ticks on the way: sent at now-24.
        s.handle_packet(now_ms, &small_position(3, (now - 20) as u16, 100));
        assert!(moved(&mut s));
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 25, 200, 0, 0))]));
        assert!(
            !moved(&mut s),
            "an older batched entry loses to a full report"
        );
        // Stamped before the full report, but sent after it.
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 22, 250, 0, 0))]));
        assert!(moved(&mut s), "sent after the full report, so newer");
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 10, 300, 0, 0))]));
        assert!(moved(&mut s));
        s.handle_packet(now_ms, &small_position(3, (now - 15) as u16, 400));
        assert!(
            !moved(&mut s),
            "an older full report loses to a batched entry"
        );
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 300);
        s.handle_packet(now_ms, &small_position(3, now as u16, 500));
        assert!(moved(&mut s));
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 500);
    }

    /// An entry for a player the session doesn't know is skipped, and the rest of
    /// the packet still applies.
    #[test]
    fn a_batched_entry_for_an_unknown_player_is_skipped() {
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(
            now_ms,
            &batched_small(&[(9, motion(now, 10, 0, 0)), (3, motion(now, 20, 0, 0))]),
        );
        assert!(moved(&mut s));
        assert!(s.player(9).is_none());
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 20);
    }

    /// A weapon report for player 3 at x = `x`, stamped `time`.
    fn weapon_report(time: u16, x: i16) -> Vec<u8> {
        let mut weapon = WeaponInfo::default();
        weapon.set_kind(1);
        let mut b = Vec::new();
        oss_proto::S2CWeapon {
            time,
            x,
            y: 6000,
            player_id: 3,
            c2s_latency: 4,
            weapon,
            ..Default::default()
        }
        .encode(&mut b);
        b
    }

    fn encoded(p: &impl Packet) -> Vec<u8> {
        let mut b = Vec::new();
        p.encode(&mut b);
        b
    }

    /// What the server does to your ship leaves a flash for the next update: a
    /// warp, a ship reset, a new ship (but not spectating, which clears it), and
    /// entering an arena in a ship. Another player's ship change does not.
    #[test]
    fn server_moves_of_your_ship_leave_a_flash() {
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.players.insert(7, player(7));
        s.players.insert(8, player(8));
        s.pid = Some(7);
        s.state = State::Playing;
        assert!(!s.flash_pending());
        s.handle_packet(0, &encoded(&s2c::WarpTo { x: 512, y: 512 }));
        assert!(s.flash_pending(), "warp");
        s.flash_pending = false;
        s.handle_packet(0, &encoded(&s2c::ShipReset {}));
        assert!(s.flash_pending(), "ship reset");
        s.flash_pending = false;
        let change = |pid, ship| encoded(&s2c::ShipChange { ship, pid, freq: 0 });
        s.handle_packet(0, &change(8, 2));
        assert!(!s.flash_pending(), "someone else's ship");
        s.handle_packet(0, &change(7, 2));
        assert!(s.flash_pending(), "your new ship");
        s.handle_packet(0, &change(7, SPECTATOR as i8));
        assert!(!s.flash_pending(), "spectating clears it");
        s.handle_packet(0, &encoded(&s2c::WarpTo { x: 512, y: 512 }));
        s.handle_packet(0, &encoded(&s2c::ShipReset {}));
        assert!(!s.flash_pending(), "a spectator has no ship to place");
        // Entering an arena: in a ship, the first update flashes; as a spectator
        // not, and a flash left over from before is dropped.
        for (ship, flashes) in [(0, true), (SPECTATOR, false)] {
            s.flash_pending = !flashes;
            s.state = State::EnteringArena;
            s.entering_done = true;
            s.players.get_mut(&7).unwrap().ship = ship;
            s.maybe_playing();
            assert_eq!(s.state, State::Playing);
            assert_eq!(s.flash_pending(), flashes, "entering as ship {ship}");
        }
    }

    /// The reports carried by the move events now waiting, in order.
    fn moves(s: &mut Session) -> Vec<RemotePosition> {
        let mut out = Vec::new();
        while let Some(e) = s.poll_event() {
            if let SessionEvent::PlayerMoved(3, pos) = e {
                out.push(pos);
            }
        }
        out
    }

    /// A shot and a batched entry for one player, taken before events are read,
    /// in either order. Each move event carries its own report, so the shot is in
    /// exactly one of them, at the place it was fired from. Read from the player's
    /// latest position instead, as the game used to, both events showed the
    /// batched entry (the shot lost) or both the shot (fired twice).
    #[test]
    fn a_shot_and_a_batched_entry_in_one_read_fire_once_in_either_order() {
        // Shot first, then a later batched entry.
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &weapon_report((now - 20) as u16, 111));
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 10, 222, 0, 0))]));
        let m = moves(&mut s);
        assert_eq!(m.len(), 2);
        let shots: Vec<_> = m.iter().filter(|p| p.weapon.is_some()).collect();
        assert_eq!(shots.len(), 1, "fired once");
        assert_eq!(shots[0].x, 111, "from where it was fired");
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 222);

        // Batched entry first, then a later shot.
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 30, 333, 0, 0))]));
        s.handle_packet(now_ms, &weapon_report((now - 20) as u16, 444));
        let m = moves(&mut s);
        assert_eq!(m.len(), 2);
        let shots: Vec<_> = m.iter().filter(|p| p.weapon.is_some()).collect();
        assert_eq!(shots.len(), 1, "fired once");
        assert_eq!(shots[0].x, 444, "from where it was fired");
        assert_eq!(m[0].x, 333);
    }

    /// A shot passed on late, its position older by when it was sent than a
    /// batched entry already taken, still fires: a report with a shot is ordered
    /// by its stamp, as the original orders every report.
    #[test]
    fn a_late_shot_still_fires() {
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &batched_small(&[(3, motion(now - 22, 100, 0, 0))]));
        assert_eq!(moves(&mut s).len(), 1);
        // Passed on at now-20 after 4 ticks on the way: sent at now-24.
        s.handle_packet(now_ms, &weapon_report((now - 20) as u16, 200));
        let m = moves(&mut s);
        assert_eq!(m.len(), 1, "taken");
        assert!(m[0].weapon.is_some(), "and fired");
    }

    /// Between two full reports without a shot, the one sent later stands, though
    /// the server may pass them on in the other order of stamps when their upload
    /// times differ.
    #[test]
    fn full_reports_are_ordered_by_when_they_were_sent() {
        let (mut s, now_ms, now) = batch_session();
        let full = |time: u32, latency: u8, x: i16| {
            let mut b = Vec::new();
            oss_proto::S2CPosition {
                time: time as u16,
                x,
                y: 8000,
                player_id: 3,
                c2s_latency: latency,
                ..Default::default()
            }
            .encode(&mut b);
            b
        };
        // Sent at now-14.
        s.handle_packet(now_ms, &full(now - 10, 4, 100));
        assert!(moved(&mut s));
        // Stamped later, but sent at now-16: older.
        s.handle_packet(now_ms, &full(now - 8, 8, 200));
        assert!(!moved(&mut s));
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 100);
    }

    /// A ship change clears the player's position but not the last report's
    /// stamp, as the original keeps it: a report sent before the change and
    /// arriving after it is still out of order, and can't show the new ship at the
    /// old ship's place.
    #[test]
    fn a_ship_change_keeps_the_last_reports_stamp() {
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &small_position(3, (now - 10) as u16, 100));
        assert!(moved(&mut s));
        let mut change = Vec::new();
        s2c::ShipChange {
            ship: 2,
            pid: 3,
            freq: 0,
        }
        .encode(&mut change);
        s.handle_packet(now_ms, &change);
        assert!(s.player(3).unwrap().position.is_none());
        s.handle_packet(now_ms, &small_position(3, (now - 12) as u16, 200));
        assert!(!moved(&mut s), "sent before the change");
        assert!(s.player(3).unwrap().position.is_none());
        s.handle_packet(now_ms, &small_position(3, now as u16, 300));
        assert!(moved(&mut s));
    }

    /// A player who leaves and comes back starts with no stamp to be older than.
    #[test]
    fn a_player_who_leaves_and_returns_starts_afresh() {
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &small_position(3, now as u16, 100));
        assert!(moved(&mut s));
        let mut leave = Vec::new();
        s2c::PlayerLeaving { pid: 3 }.encode(&mut leave);
        s.handle_packet(now_ms, &leave);
        s.players.insert(3, player(3));
        s.handle_packet(now_ms, &small_position(3, (now - 50) as u16, 200));
        assert!(moved(&mut s));
    }

    /// A shot in a report that is out of order is not lost: the report isn't
    /// taken, but its shot comes out as its own event, from where it says.
    #[test]
    fn an_out_of_order_shot_still_fires() {
        let (mut s, now_ms, now) = batch_session();
        s.handle_packet(now_ms, &small_position(3, now as u16, 100));
        assert_eq!(moves(&mut s).len(), 1);
        s.handle_packet(now_ms, &weapon_report((now - 20) as u16, 50));
        let mut shots = Vec::new();
        let mut moved = false;
        while let Some(e) = s.poll_event() {
            match e {
                SessionEvent::PlayerShot(3, pos) => shots.push(pos),
                SessionEvent::PlayerMoved(3, _) => moved = true,
                _ => {}
            }
        }
        assert!(!moved, "the older report is not taken");
        assert_eq!(shots.len(), 1, "but its shot is");
        assert_eq!(shots[0].x, 50);
        assert_eq!(s.player(3).unwrap().position.unwrap().x, 100);
        // A report without a shot, out of order, gives nothing.
        s.handle_packet(now_ms, &small_position(3, (now - 30) as u16, 60));
        assert!(s.poll_event().is_none());
    }

    #[test]
    fn stamps_extend_to_the_nearest_block() {
        assert_eq!(extend_stamp(0x1_0404, 0x3F0, 10), 0x1_03F0);
        assert_eq!(extend_stamp(0x1_07F0, 0x005, 10), 0x1_0805);
        assert_eq!(extend_stamp(0x1_0404, 0x010, 10), 0x1_0410);
        assert_eq!(extend_stamp(0x0_0003, 0x3FF, 10), 0xFFFF_FFFF);
    }

    /// Playing back, the replay's clock follows the stamps on the recorder's own
    /// position packets, which carry the server's time as the client knew it. A
    /// recording whose noted start clock is far off (taken before the time sync)
    /// still reads a batched entry's 10-bit stamp from the right block.
    #[test]
    fn playback_takes_its_clock_from_the_recorders_own_positions() {
        let mut s = Session::playback(SessionConfig::default(), 0);
        s.players.insert(3, player(3));
        let rec = |kind, time_ms, data: Vec<u8>| oss_formats::replay::Record {
            kind,
            time_ms,
            data,
        };
        s.feed(
            0,
            &rec(
                oss_formats::replay::RecordKind::Meta,
                0,
                b"server_ticks=0".to_vec(),
            ),
        );
        let server = 123_456_789u32;
        let mut own = Vec::new();
        C2SPosition {
            time: server,
            ..Default::default()
        }
        .encode(&mut own);
        // Sent 2.0 s into the recording, fed a frame later.
        s.feed(
            2_016,
            &rec(oss_formats::replay::RecordKind::ClientPacket, 2_000, own),
        );
        assert_eq!(
            s.server_ticks(2_000),
            server,
            "the record's time, not the feed's"
        );
        assert_eq!(s.server_ticks(2_500), server + 50);
        s.feed(
            2_500,
            &rec(
                oss_formats::replay::RecordKind::ServerPacket,
                2_500,
                batched_small(&[(3, motion(server + 40, 10, 0, 0))]),
            ),
        );
        assert!(moved(&mut s));
        assert_eq!(
            s.player(3).unwrap().position.unwrap().server_ticks,
            server + 40
        );
    }

    /// A zone whose billing server is down answers every login with
    /// [`login_code::NO_SCORES`], which is a success code -- Continuum enters and
    /// reports it. Treating it as a failure made every billerless zone impossible
    /// to join, a subgame started without `Subbill` among them. Entering silently
    /// would be the other half of the bug: the player has to be told.
    #[test]
    fn no_scores_enters_the_arena_and_says_so() {
        let response = |code: u8| {
            let mut p = [0u8; 36];
            p[0] = s2c::kind::LOGIN_RESPONSE;
            p[1] = code;
            p
        };
        let run = |code: u8| {
            let mut s = Session::new(SessionConfig::default(), 0, 1);
            s.handle_packet(0, &response(code));
            s.events.into_iter().collect::<Vec<_>>()
        };

        // Both success codes log in; only NO_SCORES explains itself.
        let ok = run(login_code::OK);
        assert!(matches!(ok.first(), Some(SessionEvent::LoggedIn)));
        assert!(
            !ok.iter().any(|e| matches!(e, SessionEvent::Chat { .. })),
            "a plain OK login should not announce anything"
        );

        let no_scores = run(login_code::NO_SCORES);
        assert!(
            matches!(no_scores.first(), Some(SessionEvent::LoggedIn)),
            "NO_SCORES is a success code, not a login failure"
        );
        let notice = no_scores.iter().find_map(|e| match e {
            SessionEvent::Chat { kind, text, .. } if *kind == chat_type::ARENA => Some(text),
            _ => None,
        });
        assert_eq!(
            notice.map(String::as_str),
            Some("Scores are not available in this zone.")
        );

        // Spectator-only lets you in to watch, and says so.
        let spec = run(login_code::SPEC_ONLY);
        assert!(matches!(spec.first(), Some(SessionEvent::LoggedIn)));
        assert!(spec.iter().any(|e| matches!(
            e,
            SessionEvent::Chat { text, .. } if text.contains("watch only")
        )));

        // A code that really is a refusal still refuses.
        let bad = run(login_code::BAD_PASSWORD);
        assert!(matches!(
            bad.first(),
            Some(SessionEvent::LoginFailed {
                code: login_code::BAD_PASSWORD,
                ..
            })
        ));
    }

    /// `0x10` is ASSS's "no name" refusal and Subspace Server .NET's "yes, and
    /// fill in the registration form". A login that carried a name cannot have
    /// been refused for having none, so with a name it is the .NET yes: the
    /// player is let in and the form is asked for. With a blank name it is
    /// still ASSS's refusal, whatever byte 19 holds -- ASSS leaves it
    /// uninitialised on that path. And the byte alone asks for the form on any
    /// success code.
    #[test]
    fn code_0x10_is_a_yes_with_a_form_unless_the_name_was_blank() {
        let response = |code: u8, demo: u8| {
            let mut p = [0u8; 36];
            p[0] = s2c::kind::LOGIN_RESPONSE;
            p[1] = code;
            p[19] = demo;
            p
        };
        let run = |name: &str, code: u8, demo: u8| {
            let cfg = SessionConfig {
                name: name.into(),
                ..Default::default()
            };
            let mut s = Session::new(cfg, 0, 1);
            s.handle_packet(0, &response(code, demo));
            let wanted = s.registration_wanted();
            (s.events.into_iter().collect::<Vec<_>>(), wanted)
        };

        let (events, wanted) = run("Ace", login_code::NO_NAME, 1);
        assert!(
            matches!(events.first(), Some(SessionEvent::LoggedIn)),
            "{events:?}"
        );
        assert!(events.contains(&SessionEvent::RegistrationWanted));
        assert!(wanted);

        let (events, _) = run("", login_code::NO_NAME, 0xCC);
        assert!(matches!(
            events.first(),
            Some(SessionEvent::LoginFailed {
                code: login_code::NO_NAME,
                ..
            })
        ));

        let (events, wanted) = run("Ace", login_code::OK, 1);
        assert!(events.contains(&SessionEvent::RegistrationWanted) && wanted);
        let (events, wanted) = run("Ace", login_code::OK, 0);
        assert!(!events.contains(&SessionEvent::RegistrationWanted) && !wanted);
    }

    /// The arena list used to reach the game as "some other packet", which the
    /// game ignores, so `?arena` answered and nothing appeared. It is its own
    /// event now, with your own arena -- sent with its count negated -- said
    /// in words rather than in a sign.
    #[test]
    fn the_arena_list_arrives_as_its_own_event() {
        let list = s2c::ArenaList {
            arenas: vec![
                s2c::ArenaEntry {
                    name: b"duel".to_vec(),
                    population: 2,
                },
                s2c::ArenaEntry {
                    name: b"0".to_vec(),
                    population: -9,
                },
                s2c::ArenaEntry {
                    name: b"empty".to_vec(),
                    population: 0,
                },
            ],
        };
        let mut data = Vec::new();
        list.encode(&mut data);
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.handle_packet(0, &data);
        let got: Vec<_> = s.events.into_iter().collect();
        let listed = |name: &str, players, yours| ArenaListed {
            name: name.into(),
            players,
            yours,
        };
        assert_eq!(
            got,
            vec![SessionEvent::ArenaList(vec![
                listed("duel", 2, false),
                listed("0", 9, true),
                listed("empty", 0, false),
            ])]
        );
    }

    /// The speed game's results are the client's cue that the game is over: the
    /// original rings the bell for them.
    #[test]
    fn the_speed_games_results_end_it() {
        let stats = s2c::SpeedStats {
            personal_best: 0,
            rank: 3,
            score: 120,
            top_scores: [300, 200, 120, 0, 0],
            top_pids: [4, 9, 7, -1, -1],
        };
        let mut data = Vec::new();
        stats.encode(&mut data);
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.handle_packet(0, &data);
        let got: Vec<_> = s.events.into_iter().collect();
        assert_eq!(got, vec![SessionEvent::SpeedGameOver]);
    }

    /// A redirect used to reach the game as "some other packet", which it
    /// ignored, so a zone that answers the arena request with one left the
    /// player waiting for an arena that never came. It is its own event now,
    /// with the address read the way the live servers send it (the bytes
    /// reversed) and the arena by its entry type.
    #[test]
    fn a_redirect_says_where_to_go() {
        let redirect = |ip: [u8; 4], port: u16, arena_type: i16, arena: &str| {
            let mut data = Vec::new();
            s2c::Redirect {
                ip,
                port,
                arena_type,
                arena: FixedStr::new(arena.as_bytes()),
                login_id: 7,
            }
            .encode(&mut data);
            assert_eq!(data.len(), 29, "the packet as the servers send it");
            data
        };
        let run = |data: &[u8]| {
            let mut s = Session::new(SessionConfig::default(), 0, 1);
            s.handle_packet(0, data);
            s.events.into_iter().collect::<Vec<_>>()
        };
        let went = |server: &str, arena: Option<&str>| {
            vec![SessionEvent::Redirected {
                server: server.into(),
                arena: arena.map(str::to_string),
                login_id: 7,
            }]
        };

        // 192.0.2.10 (a documentation address), written d c b a.
        let ip = [10, 2, 0, 192];
        assert_eq!(
            run(&redirect(ip, 5000, -1, "")),
            went("192.0.2.10:5000", None)
        );
        assert_eq!(
            run(&redirect(ip, 5000, -3, "duel")),
            went("192.0.2.10:5000", Some("duel"))
        );
        assert_eq!(
            run(&redirect(ip, 5001, 2, "")),
            went("192.0.2.10:5001", Some("2"))
        );

        // Nowhere to go: no event, and the session is not hung up.
        assert!(run(&redirect([0; 4], 5000, -1, "")).is_empty());
        assert!(run(&redirect(ip, 0, -1, "")).is_empty());
    }

    /// The name and password go as the original client sends them: one
    /// Windows-1252 byte a character, at most 31 bytes, then NUL.
    #[test]
    fn the_login_goes_in_windows_1252_bounded_as_the_original() {
        let long = format!("\u{a3}{}", "a".repeat(40));
        let cfg = SessionConfig {
            name: "Zo\u{eb}".into(),
            password: long,
            ..Default::default()
        };
        let mut s = Session::new(cfg, 0, 1);
        s.send_login();
        let login = c2s::Login::decode(&s.buf.clone()).expect("a login went out");
        assert_eq!(
            login.name.0[..4],
            [b'Z', b'o', 0xEB, 0],
            "one byte for the e"
        );
        assert_eq!(login.password.0[0], 0xA3, "one byte for the pound sign");
        assert!(login.password.0[1..31].iter().all(|&b| b == b'a'));
        assert_eq!(login.password.0[31], 0, "31 bytes, then NUL");
    }

    /// The registration form's text goes as the original client sends it: one
    /// Windows-1252 byte a character, each field at most its length less one,
    /// then NUL; a character with no byte goes as `?`.
    #[test]
    fn the_registration_form_goes_in_windows_1252_bounded() {
        let form = RegistrationForm {
            real_name: " Zo\u{eb} \u{dc}nvented ".into(),
            email: "e".repeat(80),
            city: "\u{430}b".into(),
            state: "\u{20ac}".repeat(30),
            age: 30,
            from_home: true,
            from_work: false,
            from_school: false,
            sex: None,
        };
        let p = super::registration_packet(&form);
        assert_eq!(p.real_name.as_bytes(), b"Zo\xEB \xDCnvented");
        assert_eq!(p.email.as_bytes(), &[b'e'; 63][..], "63 bytes");
        assert_eq!(p.email.0[63], 0, "then NUL");
        assert_eq!(p.city.as_bytes(), b"?b", "no byte: ?");
        assert_eq!(p.state.as_bytes(), &[0x80; 23][..], "one byte a euro sign");
        assert_eq!(p.state.0[23], 0, "then NUL");
        let mut wire = Vec::new();
        p.encode(&mut wire);
        assert_eq!(wire.len(), Registration::LEN);
    }

    #[test]
    fn windows_1252_one_byte_a_character_or_refused() {
        use super::windows_1252::encode;
        assert_eq!(encode("abc"), Ok(b"abc".to_vec()));
        assert_eq!(encode("\u{a3}\u{e9}\u{ff}"), Ok(vec![0xA3, 0xE9, 0xFF]));
        assert_eq!(
            encode("\u{20ac}\u{2019}\u{178}"),
            Ok(vec![0x80, 0x92, 0x9F])
        );
        assert_eq!(encode("a\u{142}b"), Err('\u{142}'), "Polish l is not in it");
        assert_eq!(encode("\u{430}"), Err('\u{430}'), "nor Cyrillic");
        assert_eq!(encode("\u{81}"), Err('\u{81}'), "nor a C1 control");
    }

    /// A name or password with a character no zone can receive is not sent:
    /// no login goes out, the caller is told, the connection is closed, and no
    /// log line holds the character -- nor any of the password.
    /// The session never sends a login with an empty password, nor one that
    /// begins with NUL -- empty to a zone, which reads the field as a C string.
    /// Whoever asked for it, the bot included: no login goes, the caller is
    /// told, and the connection is closed.
    #[test]
    fn an_empty_password_is_never_sent() {
        for password in ["", "\0secret"] {
            let cfg = SessionConfig {
                name: "Ace".into(),
                password: password.into(),
                ..Default::default()
            };
            let mut s = Session::new(cfg, 0, 1);
            let ((), lines) = logged(|| s.send_login());
            assert!(
                c2s::Login::decode(&s.buf.clone()).is_err(),
                "{password:?}: no login went out"
            );
            assert!(
                s.events
                    .iter()
                    .any(|e| matches!(e, SessionEvent::LoginNotSent { .. })),
                "{password:?}: the caller is told"
            );
            assert!(lines.iter().all(|(_, l)| !l.contains("secret")));
        }
    }

    /// A password of nothing but spaces, handed to the session, goes as given,
    /// byte for byte as the original sends it: it is the form and the command
    /// line that refuse one, before a session is made.
    #[test]
    fn a_password_of_spaces_is_sent_as_given() {
        let cfg = SessionConfig {
            name: "Ace".into(),
            password: "   ".into(),
            ..Default::default()
        };
        assert!(!password_is_sendable(&cfg.password));
        let mut s = Session::new(cfg, 0, 1);
        s.send_login();
        let login = c2s::Login::decode(&s.buf.clone()).expect("a login went out");
        assert_eq!(login.password.0[..4], *b"   \0");
    }

    /// Once the zone has let the login in, a second login answer -- a refusal
    /// above all -- is not acted on.
    #[test]
    fn a_login_answer_after_admission_is_ignored() {
        let mut ok = [0u8; 36];
        ok[0] = s2c::kind::LOGIN_RESPONSE;
        ok[1] = login_code::OK;
        let mut bad = ok;
        bad[1] = login_code::BAD_PASSWORD;
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.handle_packet(0, &ok);
        s.handle_packet(0, &bad);
        assert_eq!(s.admitted_with(), Some(login_code::OK));
        assert!(
            !s.events
                .iter()
                .any(|e| matches!(e, SessionEvent::LoginFailed { .. })),
            "the second answer is ignored"
        );
    }

    /// A zone that offered to create the name and then let the login in has
    /// settled the matter: the offer goes, and a yes to it sends nothing.
    #[test]
    fn an_offer_to_create_the_name_goes_when_the_login_is_let_in() {
        let mut new_user = [0u8; 36];
        new_user[0] = s2c::kind::LOGIN_RESPONSE;
        new_user[1] = login_code::NEW_USER;
        let mut ok = new_user;
        ok[1] = login_code::OK;
        let cfg = SessionConfig {
            name: "Ace".into(),
            password: "Invented12".into(),
            ..Default::default()
        };
        let mut s = Session::new(cfg, 0, 1);
        s.handle_packet(0, &new_user);
        assert!(s.new_user_offered(), "offered");
        s.handle_packet(0, &ok);
        assert_eq!(s.admitted_with(), Some(login_code::OK));
        assert!(!s.new_user_offered(), "the offer goes");
        s.buf.clear();
        assert!(!s.create_account(), "a yes is not taken");
        assert!(s.buf.is_empty(), "and nothing is sent");
    }

    /// The bytes on the wire, public form: a normal login and a registration
    /// carry the same name and password fields, one Windows-1252 byte a
    /// character, at most 31 then NUL, the rest of the field zero.
    #[test]
    fn the_wire_bytes_for_a_login_and_a_registration() {
        let cases: Vec<(String, Vec<u8>)> = vec![
            ("pw".into(), b"pw".to_vec()),
            (" sp ace ".into(), b" sp ace ".to_vec()),
            ("pre*zone".into(), b"pre*zone".to_vec()),
            ("\u{a3}\u{e9}\u{20ac}".into(), vec![0xA3, 0xE9, 0x80]),
            ("a".repeat(31), vec![b'a'; 31]),
            ("b".repeat(32), vec![b'b'; 31]),
            ("c".repeat(33), vec![b'c'; 31]),
            ("d".repeat(64), vec![b'd'; 31]),
        ];
        for (password, want) in cases {
            for register in [false, true] {
                let cfg = SessionConfig {
                    name: "Zo\u{eb}".into(),
                    password: password.clone(),
                    ..Default::default()
                };
                let mut s = Session::new(cfg, 0, 1);
                s.new_user_sent = register;
                s.send_login();
                let login = c2s::Login::decode(&s.buf.clone()).expect("a login went out");
                assert_eq!(login.flags, u8::from(register));
                let mut field = [0u8; 32];
                field[..want.len()].copy_from_slice(&want);
                assert_eq!(login.password.0, field, "{password:?} register={register}");
                let mut name = [0u8; 32];
                name[..3].copy_from_slice(&[b'Z', b'o', 0xEB]);
                assert_eq!(login.name.0, name);
            }
        }
    }

    #[test]
    fn an_unsendable_login_is_not_sent_and_its_characters_never_logged() {
        for (name, password, field) in [
            ("Pilot", "secret\u{142}pw", "password"),
            ("\u{418}\u{432}\u{430}\u{43d}", "secret", "name"),
        ] {
            let cfg = SessionConfig {
                name: name.into(),
                password: password.into(),
                ..Default::default()
            };
            let mut s = Session::new(cfg, 0, 1);
            let ((), lines) = logged(|| s.send_login());
            assert!(
                c2s::Login::decode(&s.buf.clone()).is_err(),
                "no login went out"
            );
            let told = s.events.iter().find_map(|e| match e {
                SessionEvent::LoginNotSent { message } => Some(*message),
                _ => None,
            });
            assert!(told.is_some_and(|m| m.contains(field)), "{told:?}");
            for (_, line) in &lines {
                assert!(
                    !line.contains('\u{142}') && !line.contains('\u{418}'),
                    "a character logged: {line}"
                );
                assert!(!line.contains("secret"), "the password logged: {line}");
            }
            assert!(
                lines.iter().any(|(_, l)| l.contains(field)),
                "the log names the field: {lines:?}"
            );
        }
    }

    /// The code the zone let the login in with is kept: "no scores" (billing
    /// down) means the password was never checked.
    #[test]
    fn the_admitting_code_is_kept() {
        for code in [login_code::OK, login_code::NO_SCORES] {
            let mut response = [0u8; 36];
            response[0] = s2c::kind::LOGIN_RESPONSE;
            response[1] = code;
            let mut s = Session::new(SessionConfig::default(), 0, 1);
            assert_eq!(s.admitted_with(), None);
            s.handle_packet(0, &response);
            assert_eq!(s.admitted_with(), Some(code));
        }
    }

    /// The login id a redirect hands over goes out in the next login.
    #[test]
    fn the_redirect_id_goes_out_in_the_login() {
        let cfg = SessionConfig {
            password: "pw".into(),
            redirect_id: 0x0102_0304,
            ..Default::default()
        };
        let mut s = Session::new(cfg, 0, 1);
        s.send_login();
        let sent = s.buf.clone();
        let login = c2s::Login::decode(&sent).expect("a login went out");
        assert_eq!(login.redirect_id, 0x0102_0304);
    }

    /// A SubSpace-form login is the SubSpace 1.34 client's, byte for byte.
    ///
    /// Each row is the 101 bytes that client's own login code builds for an
    /// invented name, password, machine id and timezone bias, with the
    /// connection type it reports when no dial-up connection is open (4), the
    /// machine id unchanged since its last login, and the install number it
    /// keeps in the registry at zero. Ours is the session's own `send_login`.
    ///
    /// They pin every byte: the name and the password as C strings bounded by
    /// their fields (31 bytes at most, then NUL, zeros after); the machine id
    /// folded to a word at 73; 444 and 555; and nothing from 85 on -- no zone
    /// address and no port, though the session here has both.
    #[test]
    fn a_subspace_login_is_the_1_34_clients_byte_for_byte() {
        let rows: [(&str, &str, u32, i16, &str); 12] = [
            (
                "Invented Name",
                "invented",
                0x12345678,
                0,
                "\
                 0900496e76656e746564204e616d6500000000000000000000000000000000000000\
                 696e76656e7465640000000000000000000000000000000000000000000000007856\
                 34120400001a708600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "A",
                "b",
                0x000007d0,
                300,
                "\
                 09004100000000000000000000000000000000000000000000000000000000000000\
                 6200000000000000000000000000000000000000000000000000000000000000d007\
                 0000042c01d7078600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "Name Of 23 Characters..",
                "a password of 23 chars.",
                0x7fffffff,
                -60,
                "\
                 09004e616d65204f6620323320436861726163746572732e2e000000000000000000\
                 612070617373776f7264206f662032332063686172732e000000000000000000ffff\
                 ff7f04c4ffff7f8600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "twenty-four characters!!",
                "twenty-four characters!!",
                0x0badf00d,
                480,
                "\
                 09007477656e74792d666f7572206368617261637465727321210000000000000000\
                 7477656e74792d666f75722063686172616374657273212100000000000000000df0\
                 ad0b04e00150568600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "a name of thirty-one characters",
                "a password, thirty-one in all..",
                0x4d3c2b1a,
                -420,
                "\
                 090061206e616d65206f66207468697274792d6f6e65206368617261637465727300\
                 612070617373776f72642c207468697274792d6f6e6520696e20616c6c2e2e001a2b\
                 3c4d045cfe0d5a8600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "a name of thirty-two characters.",
                "a password of thirty-two bytes..",
                0x01020304,
                60,
                "\
                 090061206e616d65206f66207468697274792d74776f206368617261637465727300\
                 612070617373776f7264206f66207468697274792d74776f2062797465732e000403\
                 0201043c0005008600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "a name far longer than the field can carry, cut",
                "a password far longer than the field can carry",
                0x60000001,
                0,
                "\
                 090061206e616d6520666172206c6f6e676572207468616e20746865206669656c00\
                 612070617373776f726420666172206c6f6e676572207468616e2074686520000100\
                 006004000001608600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "star",
                "pass*zone",
                0x22221111,
                0,
                "\
                 09007374617200000000000000000000000000000000000000000000000000000000\
                 706173732a7a6f6e6500000000000000000000000000000000000000000000001111\
                 222204000022118600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "Caf\u{e9}",
                "pi\u{f1}ata\u{a3}",
                0x13579bdf,
                -60,
                "\
                 0900436166e900000000000000000000000000000000000000000000000000000000\
                 7069f1617461a300000000000000000000000000000000000000000000000000df9b\
                 571304c4ff13df8600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "^_^ {~}",
                " !\u{22}#$%&'()+,-./:;<=>?@[\u{5c}]",
                0x0f0f0f0f,
                720,
                "\
                 09005e5f5e207b7e7d00000000000000000000000000000000000000000000000000\
                 202122232425262728292b2c2d2e2f3a3b3c3d3e3f405b5c5d000000000000000f0f\
                 0f0f04d0020f0f8600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "x",
                "\u{20ac}\u{fe}\u{ff}",
                0x76543210,
                0,
                "\
                 09007800000000000000000000000000000000000000000000000000000000000000\
                 80feff00000000000000000000000000000000000000000000000000000000001032\
                 547604000076108600bc0100002b02000000000000000000000000000000000000",
            ),
            (
                "Zz",
                "0123456789",
                0x00000065,
                -720,
                "\
                 09005a7a000000000000000000000000000000000000000000000000000000000000\
                 30313233343536373839000000000000000000000000000000000000000000006500\
                 00000430fd65008600bc0100002b02000000000000000000000000000000000000",
            ),
        ];
        for (name, password, machine_id, timezone_bias, real) in rows {
            let cfg = SessionConfig {
                name: name.into(),
                password: password.into(),
                machine_id,
                timezone_bias,
                ..Default::default()
            };
            let mut s = Session::new(cfg, 0, 1);
            s.set_local_endpoint(0x0A0B_0C0D, 4242);
            s.send_login();
            let ours: String = s.buf.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(ours, real, "{name}");
        }
    }

    /// A name or password is a C string on the wire: it ends at its first
    /// NUL, and nothing typed after one is sent.
    #[test]
    fn a_login_sends_nothing_after_a_nul() {
        let cfg = SessionConfig {
            name: "Name\0hidden".into(),
            password: "pass\0hidden".into(),
            ..Default::default()
        };
        let mut s = Session::new(cfg, 0, 1);
        s.send_login();
        let login = c2s::Login::decode(&s.buf.clone()).expect("a login went out");
        let mut name = [0u8; 32];
        name[..4].copy_from_slice(b"Name");
        let mut password = [0u8; 32];
        password[..4].copy_from_slice(b"pass");
        assert_eq!(login.name.0, name);
        assert_eq!(login.password.0, password);
    }

    /// The Continuum form keeps its own fields after the version: the zone
    /// address and the local port, which zones are known to check, and zero
    /// where the SubSpace form has the folded machine id and 555.
    #[test]
    fn a_continuum_form_login_keeps_the_zone_address_and_port() {
        #[derive(Debug)]
        struct LongLogin;
        impl ClientProfile for LongLogin {
            fn login(&self) -> LoginForm {
                LoginForm::continuum(40, [0; 64])
            }
            fn security(&self, _: SecurityChallenge) -> SecurityAnswer {
                SecurityAnswer {
                    exe_checksum: 0,
                    continuum: None,
                }
            }
        }
        let cfg = SessionConfig {
            password: "pw".into(),
            machine_id: 0x1234_5678,
            client: std::sync::Arc::new(LongLogin),
            ..Default::default()
        };
        let mut s = Session::new(cfg, 0, 1);
        s.set_local_endpoint(0x0A0B_0C0D, 4242);
        s.send_login();
        let login = c2s::Login::decode(&s.buf.clone()).expect("a login went out");
        assert_eq!(s.buf.len(), c2s::Login::CONT_LEN);
        assert_eq!(
            (
                login.unknown1,
                login.field444,
                login.bound_ip,
                login.permission_id
            ),
            (0, 444, 0, 0)
        );
        assert_eq!((login.server_ip, login.bound_port), (0x0A0B_0C0D, 4242));
    }

    /// Hyperspace, 2026-11-17: the zone said exactly what was wrong in a login
    /// text, then refused with the "busy" code, and the client showed only
    /// "server busy". The player retried, and the lockout grew. The zone's own
    /// words now come with the refusal.
    #[test]
    fn a_refusal_carries_the_zones_own_words() {
        let text = s2c::LoginText {
            text: b"You have tried too many wrong passwords. Try again in a few hours".to_vec(),
        };
        let mut data = Vec::new();
        text.encode(&mut data);
        let mut response = [0u8; 36];
        response[0] = s2c::kind::LOGIN_RESPONSE;
        response[1] = login_code::SERVER_BUSY;

        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.handle_packet(0, &data);
        s.handle_packet(0, &response);
        let failed = s.events.iter().find_map(|e| match e {
            SessionEvent::LoginFailed {
                code,
                zone_text,
                message,
            } => Some((*code, zone_text.clone(), *message)),
            _ => None,
        });
        let (code, zone_text, message) = failed.expect("refused");
        assert_eq!(code, login_code::SERVER_BUSY);
        assert_eq!(
            zone_text.as_deref(),
            Some("You have tried too many wrong passwords. Try again in a few hours")
        );
        assert!(message.contains("wait"), "busy says to wait: {message}");

        // Without a text first, there is none, and the code speaks alone.
        let mut s = Session::new(SessionConfig::default(), 0, 1);
        s.handle_packet(0, &response);
        assert!(s.events.iter().any(|e| matches!(
            e,
            SessionEvent::LoginFailed {
                zone_text: None,
                ..
            }
        )));
    }

    /// Every refusal code has words of its own, and the ones where trying again
    /// cannot help, or can make it worse, say so.
    #[test]
    fn every_refusal_says_what_to_do() {
        let refusals = (0u8..=0x13).filter(|c| !login_succeeded(*c));
        for code in refusals {
            let m = login_message(code);
            assert!(
                !m.contains("code this client does not know"),
                "{code:#04x}: {m}"
            );
        }
        for code in [
            login_code::LOCKED,
            login_code::NO_PERMISSION,
            login_code::NO_PERMISSION2,
            login_code::TOO_MANY_POINTS,
            login_code::TOO_MANY_DEMO,
            login_code::NO_DEMO,
        ] {
            assert!(
                login_message(code).contains("will not help"),
                "{code:#04x}: {}",
                login_message(code)
            );
        }
        for code in [login_code::BAD_PASSWORD, login_code::SERVER_BUSY] {
            assert!(login_message(code).contains("lock"), "{code:#04x}");
        }
        assert!(login_succeeded(login_code::OK));
        assert!(login_succeeded(login_code::NO_SCORES));
        assert!(login_succeeded(login_code::SPEC_ONLY));
    }

    /// The optional-graphics byte, by connection. Off a Continuum-encrypted
    /// connection the byte is 1, the only way to be offered graphics at all; a
    /// bot that wants none sends the short packet with no byte. (The Continuum
    /// case, where the byte is 0, needs Continuum's encryption, which this
    /// repository does not build; it is one `matches!` in `optional_graphics`.)
    #[test]
    fn optional_graphics_are_asked_for_by_connection() {
        let wanting = Session::new(
            SessionConfig {
                want_lvz: true,
                ..Default::default()
            },
            0,
            1,
        );
        assert_eq!(wanting.optional_graphics(), Some(1));
        let bot = Session::new(SessionConfig::default(), 0, 1);
        assert_eq!(bot.optional_graphics(), None);
    }

    #[test]
    fn go_arena_targets_follow_continuum() {
        // The first entry reads an arena given at start the same way: a
        // number is that public arena, not an arena named with digits.
        for (given, want_type, want_name) in [
            (Some("4"), 4, ""),
            (Some(" duel "), c2s::arena_type::NAMED, "duel"),
            (Some(""), c2s::arena_type::ANY_PUBLIC, ""),
            (None, c2s::arena_type::ANY_PUBLIC, ""),
        ] {
            let cfg = SessionConfig {
                arena: given.map(str::to_string),
                ..Default::default()
            };
            let mut s = Session::new(cfg, 0, 1);
            s.go_arena();
            let go = c2s::GoArena::decode(&s.buf).expect("an arena entry");
            assert_eq!(
                (go.arena_type, go.arena.to_str()),
                (want_type, Some(want_name)),
                "{given:?}"
            );
        }
        let (t, n) = arena_target("");
        assert_eq!((t, n.to_str()), (c2s::arena_type::ANY_PUBLIC, Some("")));
        // Digits name a public arena by number, in the type field itself.
        let (t, n) = arena_target("4");
        assert_eq!((t, n.to_str()), (4, Some("")));
        let (t, n) = arena_target("duel");
        assert_eq!((t, n.to_str()), (c2s::arena_type::NAMED, Some("duel")));
        // A number too large for the field is clamped, not wrapped negative.
        assert_eq!(arena_target("65535").0, i16::MAX);
    }

    /// The check as the session that sends the login makes it: opened by name
    /// with a mechanism of each era, it knows which form the zone will expect
    /// before it has connected, though the mechanism's cipher reports no kind.
    #[test]
    fn a_session_checks_its_login_against_its_mechanisms_era() {
        use crate::security::{MechanismRegistry, SecurityMode, client_handshake, context};
        use crate::test_zone::dummy_mechanism;

        let subspace_form = LoginForm::vie();
        let continuum_form = LoginForm::continuum(0, [0; 64]);
        for era in [Era::Continuum, Era::SubSpace, Era::Modern] {
            let mut registry = MechanismRegistry::builtin();
            registry
                .register(dummy_mechanism("dummy@example.org", "Dummy", era, 2000))
                .unwrap();
            let named = SecurityMode::parse("dummy@example.org", &registry).unwrap();
            let negotiation = client_handshake(&registry, &named, &context(1, None, None)).unwrap();
            let session = Session::with_negotiation(SessionConfig::default(), 0, negotiation);
            let continuum = era == Era::Continuum;
            assert_eq!(
                session.login_complaint(&continuum_form).is_none(),
                continuum,
                "{era:?}, Continuum form"
            );
            assert_eq!(
                session.login_complaint(&subspace_form).is_none(),
                !continuum,
                "{era:?}, SubSpace form"
            );
        }
        // Without a mechanism, and before any cipher, there is nothing to go on.
        let plain = Session::new(SessionConfig::default(), 0, 1);
        assert_eq!(plain.login_complaint(&continuum_form), Option::None);
        assert_eq!(plain.login_complaint(&subspace_form), Option::None);
    }

    /// The pairing the session cannot otherwise catch: the profile picks the login
    /// form, the handshake picks the cipher, and a zone that disagrees drops the
    /// login silently. Every arm is pinned, including the two that must stay quiet.
    #[test]
    fn a_login_form_must_match_the_cipher_it_is_sent_under() {
        use CipherKind::*;

        // A session that does not know its mechanism goes by its cipher's kind.
        let check = |k: Option<CipherKind>, continuum_form| {
            login_form_mismatch(login_era(Option::None, k), continuum_form)
        };

        // The three that mean "the zone expects the SubSpace form".
        for k in [Vie, None, OpenSec] {
            assert!(
                check(Some(k), true).is_some(),
                "{k:?} + Continuum form is a mismatch"
            );
            assert_eq!(
                check(Some(k), false),
                Option::None,
                "{k:?} + SubSpace form is right"
            );
        }

        assert!(check(Some(Continuum), false).is_some());
        assert_eq!(check(Some(Continuum), true), Option::None);

        // `Other` is the `Cipher` trait's default, so an external cipher that does not
        // override `kind()` lands here. It must read as "cannot tell" in **both**
        // directions -- never as a mismatch, which would cry wolf at every private
        // implementation, and never as agreement either.
        assert_eq!(check(Some(Other), true), Option::None);
        assert_eq!(check(Some(Other), false), Option::None);

        // Before the cipher is known there is nothing to compare. In practice this
        // cannot happen -- `Connection::establish` sets the cipher before it pushes
        // `Connected`, and `send_login` runs from that arm -- but the signature allows
        // it and silence is the only safe answer.
        assert_eq!(check(Option::None, true), Option::None);
        assert_eq!(check(Option::None, false), Option::None);
    }
}
