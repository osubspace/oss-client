//! End-to-end: a session logs in to a scripted zone through the real transport (VIE
//! encryption, reliable delivery, sized map transfer), enters an arena, downloads the
//! map, answers the security check, sends positions and chats.

use std::io::Write;

use oss_net::{Config, Event, Server, VieAcceptor};
use oss_proto::common::PlayerData;
use oss_proto::s2c::{
    ChatBody, EnteringArena, Green, IncomingFile, LoginResponse, MapData, MapFile, MapFilename,
    PlayerEntering, PlayerId, S2CChat, Security,
};
use oss_proto::{C2SPacket, ClientSettings, FixedStr, Packet, checksum};
use oss_session::replay::{Player as ReplayPlayer, Recorder};
use oss_session::{OwnPosition, Session, SessionConfig, SessionEvent, State, chat_type};

const ADDR: u32 = 1;
const KEY: u32 = 0x1234_5678;

/// A tiny map: a few walls, no tileset.
fn map_bytes() -> Vec<u8> {
    let mut v = Vec::new();
    for (x, y, t) in [(10u32, 10u32, 1u32), (11, 10, 1), (512, 500, 5)] {
        v.extend_from_slice(&(x | (y << 12) | (t << 24)).to_le_bytes());
    }
    v
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn player(pid: i16, name: &str, ship: i8) -> PlayerData {
    PlayerData {
        pid,
        name: FixedStr::new(name.as_bytes()),
        ship,
        freq: 0,
        ..Default::default()
    }
}

/// How the zone treats a name it is given.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Names {
    /// Any name is let in.
    #[default]
    Any,
    /// A name is "unknown" (login code `0x01`) until a login asks for it to be
    /// created -- the `oss-biller` `Ask` policy.
    AskFirst,
    /// "Unknown", whatever the login asks: a broken or hostile zone.
    NeverCreate,
}

#[derive(Default)]
struct Zone {
    settings: Vec<u8>,
    names: Names,
    got_login: Option<String>,
    /// The login packet's "new user" byte, as the zone received it.
    login_flags: Option<u8>,
    /// That byte for every login received, in order.
    logins: Vec<u8>,
    /// Every login's password field, machine id and timezone bias, in order.
    login_fields: Vec<(Vec<u8>, u32, i16)>,
    /// Arena requests received.
    go_arenas: usize,
    /// The screen size each arena request reported, in order.
    go_sizes: Vec<(i16, i16)>,
    /// The login reply's demographics byte: non-zero asks for the form.
    demo_data: u8,
    /// The registration form, when one arrived, and how long it was.
    registration: Option<(oss_proto::c2s::Registration, usize)>,
    /// The client's connection closed.
    disconnected: bool,
    /// The login exactly as it arrived: length, type byte and client version. ASSS
    /// checks the length against the client type the encryption chose, so these are
    /// what decides whether a zone accepts us at all.
    login_wire: Option<(usize, u8, u16)>,
    /// Length of the C2S `0x1A` the client answered with.
    security_len: Option<usize>,
    security: Option<oss_proto::c2s::SecurityResponse>,
    positions: Vec<oss_proto::C2SPosition>,
    chats: Vec<String>,
    greens: Vec<(i16, i16, i16)>,
    /// Files requested, in order (0 = the map).
    requests: Vec<u16>,
    /// Whether the client asked for the news file (C2S `0x0D`).
    asked_for_news: bool,
    /// Answer the arena request with this redirect instead of the arena.
    redirect: Option<oss_proto::s2c::Redirect>,
    /// The login's redirect id, as the zone received it.
    redirect_id: Option<u32>,
}

/// Stand-in LVZ contents (the session doesn't parse them).
const LVZ: &[u8] = b"CONT fake lvz bytes";

/// The zone's news file, served like ASSS does: an S2C `0x10` with no name,
/// zlib-compressed, over a sized transfer.
const NEWS: &[u8] = b"Welcome to the test zone.
Second line.";

impl Zone {
    fn handle(&mut self, server: &mut Server<u32>, pkt: &[u8]) {
        let mut out = Vec::new();
        let mut send = |server: &mut Server<u32>, p: &dyn Fn(&mut Vec<u8>)| {
            out.clear();
            p(&mut out);
            server.send(&ADDR, &out, true);
        };
        // ASSS registers `PLogin` for both `C2S_LOGIN` and `C2S_CONTLOGIN` and tells
        // the forms apart by the client type its encryption chose, not by the type
        // byte. This zone does the same, so a Continuum-form login is not silently
        // ignored here the way it was before.
        let decoded = match C2SPacket::decode(pkt).expect("valid C2S") {
            C2SPacket::ContLogin(c) => C2SPacket::Login(c.0),
            other => other,
        };
        match decoded {
            C2SPacket::Login(l) => {
                self.got_login = l.name.to_str().map(str::to_string);
                self.login_flags = Some(l.flags);
                self.logins.push(l.flags);
                self.login_fields
                    .push((l.password.0.to_vec(), l.machine_id, l.timezone_bias));
                self.login_wire = Some((pkt.len(), l.kind, l.client_version));
                self.redirect_id = Some(l.redirect_id);
                let code = match self.names {
                    Names::Any => 0,
                    Names::AskFirst if l.flags == 1 => 0,
                    Names::AskFirst | Names::NeverCreate => 1,
                };
                send(server, &|o| {
                    LoginResponse {
                        code,
                        server_version: 134,
                        news_checksum: checksum::crc32(NEWS),
                        demo_data: self.demo_data,
                        ..Default::default()
                    }
                    .encode(o)
                });
            }
            C2SPacket::Registration(r) => self.registration = Some((*r, pkt.len())),
            C2SPacket::GoArena(go) => {
                self.go_arenas += 1;
                self.go_sizes.push((go.x_res, go.y_res));
                if let Some(r) = self.redirect.clone() {
                    send(server, &|o| r.encode(o));
                    return;
                }
                assert_eq!(go.optional_graphics, Some(1), "asks for LVZ files");
                let settings = ClientSettings::default();
                self.settings = settings.to_bytes();
                let s = self.settings.clone();
                let map = map_bytes();
                send(server, &|o| {
                    PlayerId {
                        pid: 5,
                        arena: None,
                    }
                    .encode(o)
                });
                send(server, &|o| o.extend_from_slice(&s));
                send(server, &|o| {
                    PlayerEntering {
                        players: vec![player(5, "tester", 8), player(9, "other", 2)],
                    }
                    .encode(o)
                });
                send(server, &|o| {
                    MapFilename::Files(vec![
                        MapFile {
                            name: FixedStr::new(b"tiny.lvl"),
                            checksum: checksum::crc32(&map),
                            size: 0,
                        },
                        MapFile {
                            name: FixedStr::new(b"art.lvz"),
                            checksum: checksum::crc32(LVZ),
                            size: LVZ.len() as u32 + 17,
                        },
                    ])
                    .encode(o)
                });
                send(server, &|o| EnteringArena {}.encode(o));
                send(server, &|o| {
                    Security {
                        green_seed: 7,
                        door_seed: 9,
                        timestamp: 0,
                        key: KEY,
                    }
                    .encode(o)
                });
            }
            C2SPacket::MapRequest(r) => {
                let index = r.index.unwrap_or(0);
                self.requests.push(index);
                let mut p = Vec::new();
                match index {
                    0 => MapData {
                        name: FixedStr::new(b"tiny.lvl"),
                        data: zlib(&map_bytes()),
                    },
                    _ => MapData {
                        name: FixedStr::new(b"art.lvz"),
                        data: LVZ.to_vec(),
                    },
                }
                .encode(&mut p);
                server.connection_mut(&ADDR).unwrap().send_sized(p);
            }
            C2SPacket::NewsRequest(_) => {
                self.asked_for_news = true;
                let mut p = Vec::new();
                IncomingFile {
                    name: FixedStr::default(),
                    data: zlib(NEWS),
                }
                .encode(&mut p);
                server.connection_mut(&ADDR).unwrap().send_sized(p);
            }
            C2SPacket::SecurityResponse(r) => {
                self.security_len = Some(pkt.len());
                self.security = Some(r);
            }
            C2SPacket::Position(p) => self.positions.push(p),
            C2SPacket::TakeGreen(g) => {
                self.greens.push((g.x, g.y, g.prize));
                // Tell the client someone else took one too.
                let other = Green {
                    time: g.time,
                    x: 40,
                    y: 41,
                    prize: 3,
                    pid: 9,
                };
                send(server, &|o| other.encode(o));
            }
            C2SPacket::Chat(c) => {
                let text = String::from_utf8_lossy(&c.0.text).into_owned();
                self.chats.push(text.clone());
                let reply = S2CChat(ChatBody {
                    kind: chat_type::PUBLIC,
                    sound: 0,
                    pid: 9,
                    text: b"hi tester".to_vec(),
                });
                send(server, &|o| reply.encode(o));
            }
            _ => {}
        }
    }
}

/// One 10 ms step of a session talking to a scripted zone, returning what the
/// session reported.
fn step(
    client: &mut Session,
    server: &mut Server<u32>,
    zone: &mut Zone,
    now: &mut u64,
) -> Vec<SessionEvent> {
    *now += 10;
    client.tick(*now);
    while let Some(d) = client.poll_transmit() {
        server.handle_datagram(*now, ADDR, &d);
    }
    server.tick(*now);
    while let Some((_, ev)) = server.poll_event() {
        match ev {
            Event::Packet(p) => zone.handle(server, &p),
            Event::Disconnected(_) => zone.disconnected = true,
            _ => {}
        }
    }
    while let Some((_, d)) = server.poll_transmit() {
        client.handle_datagram(*now, &d);
    }
    std::iter::from_fn(|| client.poll_event()).collect()
}

/// A new screen size goes to the zone with the next arena entry, as the original
/// clients send it: only in the arena login. Setting it sends nothing by itself.
#[test]
fn a_new_screen_size_goes_with_the_next_arena_entry() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        name: "tester".into(),
        password: "pw".into(),
        want_lvz: true,
        resolution: (1280, 800),
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone::default();
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
    }
    assert_eq!(zone.go_sizes, [(1280, 800)]);
    client.set_resolution((1920, 1080));
    assert_eq!(client.resolution(), (1920, 1080));
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
    }
    assert_eq!(zone.go_sizes, [(1280, 800)], "nothing sent mid-arena");
    client.change_arena("duel");
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
    }
    assert_eq!(zone.go_sizes, [(1280, 800), (1920, 1080)]);
    // Held to what the field carries: never negative, never 0.
    client.set_resolution((40_000, 0));
    client.change_arena("duel");
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
    }
    assert_eq!(zone.go_sizes[2], (32_767, 1));
}

fn vie_server() -> Server<u32> {
    let mut server = Server::new(Config::server());
    server.add_acceptor(Box::new(VieAcceptor::default()));
    server
}

/// A zone that does not know the name offers to create it, and the session
/// asks rather than answering: the first login goes out with the "new user"
/// byte clear, the offer is reported, and **the connection stays up** for the
/// answer. The yes is the same login again on the same connection with the
/// byte set (byte 1 of the packet, mervbot's `generatePassword` in
/// `clientprot.cpp`), and the zone then lets the player in.
#[test]
fn an_unknown_name_is_offered_and_created_on_the_same_connection() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        name: "newbie".into(),
        password: "pw".into(),
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone {
        names: Names::AskFirst,
        ..Default::default()
    };

    let mut offered = None;
    for _ in 0..300 {
        for ev in step(&mut client, &mut server, &mut zone, &mut now) {
            assert!(
                !matches!(ev, SessionEvent::LoginFailed { .. }),
                "an unknown name is an offer, not a refusal: {ev:?}"
            );
            if let SessionEvent::NewUserRequired { name, .. } = ev {
                offered = Some(name);
            }
        }
        if offered.is_some() {
            break;
        }
    }
    assert_eq!(
        offered.as_deref(),
        Some("newbie"),
        "the offer carries the name"
    );
    assert_eq!(zone.logins, [0], "the first login does not ask to create");
    assert!(client.new_user_offered());

    // Nothing more goes out while the player decides, however long that is.
    for _ in 0..100 {
        step(&mut client, &mut server, &mut zone, &mut now);
    }
    assert_eq!(zone.logins, [0]);
    assert_eq!(client.state(), State::LoggingIn, "still connected");

    assert!(client.create_account());
    assert!(!client.create_account(), "one yes per offer");
    let mut logged_in = false;
    for _ in 0..300 {
        logged_in |= step(&mut client, &mut server, &mut zone, &mut now)
            .iter()
            .any(|e| matches!(e, SessionEvent::LoggedIn));
        if logged_in {
            break;
        }
    }
    assert!(logged_in);
    assert_eq!(zone.logins, [0, 1], "the same connection, asking to create");

    // Both logins carry the password as typed, and this computer's machine id
    // and timezone bias. The second is what the zone stores as the new name's
    // password, so it must be exactly what the player will type next time.
    let cfg = client.config();
    let mut typed = [0u8; 32];
    typed[..2].copy_from_slice(b"pw");
    for (i, (password, machine_id, bias)) in zone.login_fields.iter().enumerate() {
        assert_eq!(password[..], typed[..], "login {i}: the password as typed");
        assert_eq!(*machine_id, cfg.machine_id, "login {i}: the machine id");
        assert_eq!(*bias, cfg.timezone_bias, "login {i}: the timezone bias");
    }
    assert_eq!(zone.login_fields.len(), 2);
    assert_eq!(cfg.machine_id, oss_session::machine::machine_id(None));
    assert_eq!(cfg.timezone_bias, oss_session::machine::timezone_bias());
}

/// A no to the zone's offer to create the name, on the wire: the connecting
/// screen's no is a disconnect. The zone is told, and no second login goes
/// out, then or after.
#[test]
fn a_no_to_creating_the_name_sends_no_second_login() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        name: "newbie".into(),
        password: "pw".into(),
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone {
        names: Names::AskFirst,
        ..Default::default()
    };
    let mut offered = false;
    for _ in 0..300 {
        offered |= step(&mut client, &mut server, &mut zone, &mut now)
            .iter()
            .any(|e| matches!(e, SessionEvent::NewUserRequired { .. }));
        if offered {
            break;
        }
    }
    assert!(offered);
    assert_eq!(zone.logins, [0]);
    client.disconnect();
    assert!(!client.new_user_offered(), "nothing is waiting any more");
    assert!(!client.create_account(), "and a yes now sends nothing");
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
    }
    assert!(zone.disconnected, "the zone was told");
    assert_eq!(zone.logins, [0], "one login, no second");
}

/// `SessionConfig::new_user` answers the offer by itself, for scripts and the
/// bot. It still waits to be told the name is new: it can never create an
/// account the zone did not first say was unknown.
#[test]
fn new_user_says_yes_by_itself_but_only_when_asked() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        password: "pw".into(),
        name: "newbie".into(),
        new_user: true,
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone {
        names: Names::AskFirst,
        ..Default::default()
    };
    let mut events = Vec::new();
    for _ in 0..400 {
        events.extend(step(&mut client, &mut server, &mut zone, &mut now));
        if events.iter().any(|e| matches!(e, SessionEvent::LoggedIn)) {
            break;
        }
    }
    assert_eq!(zone.got_login.as_deref(), Some("newbie"));
    assert_eq!(zone.logins, [0, 1]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, SessionEvent::NewUserRequired { .. })),
        "nobody is asked"
    );

    // And a known name is never asked to be created.
    let mut client = Session::new(
        SessionConfig {
            password: "pw".into(),
            name: "known".into(),
            new_user: true,
            want_lvz: true,
            ..Default::default()
        },
        now,
        0xBEEF,
    );
    let mut server = vie_server();
    let mut zone = Zone::default();
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
        if zone.go_arenas > 0 {
            break;
        }
    }
    assert_eq!(zone.logins, [0]);
}

/// A zone that answers "unknown name" to the login that asked it to create the
/// name is refusing, not offering again. Without this guard the session would
/// resend for as long as the zone kept answering.
#[test]
fn a_second_unknown_name_answer_is_a_refusal_not_a_loop() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        password: "pw".into(),
        name: "newbie".into(),
        new_user: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone {
        names: Names::NeverCreate,
        ..Default::default()
    };
    let mut failed = None;
    for _ in 0..600 {
        for ev in step(&mut client, &mut server, &mut zone, &mut now) {
            if let SessionEvent::LoginFailed { code, message, .. } = ev {
                failed = Some((code, message));
            }
        }
    }
    let (code, message) = failed.expect("refused");
    assert_eq!(code, 0x01);
    assert!(!message.contains("--"), "no command line in it: {message}");
    assert_eq!(zone.logins, [0, 1], "asked once, and no more");
}

/// A zone that wants the registration form says so in the login reply. The
/// session reports it and holds the arena request until it is answered; the
/// form that goes out is the full 766 bytes with every answer in its own
/// field, and nothing about the computer.
#[test]
fn a_zone_that_asks_for_the_form_gets_it_before_the_arena() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        password: "pw".into(),
        name: "newbie".into(),
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone {
        demo_data: 1,
        ..Default::default()
    };
    let mut wanted = false;
    for _ in 0..300 {
        wanted |= step(&mut client, &mut server, &mut zone, &mut now)
            .iter()
            .any(|e| matches!(e, SessionEvent::RegistrationWanted));
        if wanted {
            break;
        }
    }
    assert!(wanted);
    assert!(client.registration_wanted());
    for _ in 0..100 {
        step(&mut client, &mut server, &mut zone, &mut now);
    }
    assert_eq!(zone.go_arenas, 0, "the arena waits for the form");

    let form = oss_session::RegistrationForm {
        real_name: "  Ada Lovelace ".into(),
        email: "ada@example.org".into(),
        city: "London".into(),
        state: "England".into(),
        age: 36,
        from_home: true,
        from_work: false,
        from_school: true,
        sex: Some(oss_session::Sex::Female),
    };
    assert!(client.send_registration(&form));
    assert!(!client.send_registration(&form), "one form only");
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
        if zone.go_arenas > 0 {
            break;
        }
    }
    let (form, len) = zone.registration.expect("the form arrived");
    assert_eq!(len, oss_proto::c2s::Registration::LEN);
    assert_eq!(form.real_name.to_str(), Some("Ada Lovelace"));
    assert_eq!(form.email.to_str(), Some("ada@example.org"));
    assert_eq!(form.city.to_str(), Some("London"));
    assert_eq!(form.state.to_str(), Some("England"));
    assert_eq!(form.age, 36);
    assert_eq!(
        (form.from_home, form.from_work, form.from_school),
        (1, 0, 1)
    );
    assert_eq!(form.sex, b'F');
    assert_eq!(form.processor, 0);
    assert!(form.win_owner.to_str().is_none_or(str::is_empty));
    assert!(form.win_org.to_str().is_none_or(str::is_empty));
    assert!(
        form.hardware
            .iter()
            .all(|h| h.to_str().is_none_or(str::is_empty))
    );
    assert_eq!(zone.go_arenas, 1, "then the arena");
}

/// A form with only the e-mail filled in -- all Continuum requires -- goes
/// out with every other answer as not given. Sex unchosen is a 0 byte, not
/// `M` or `F`, so the zone is told nothing the player did not choose.
#[test]
fn a_form_with_only_an_email_sends_the_rest_as_not_given() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        password: "pw".into(),
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone {
        demo_data: 1,
        ..Default::default()
    };
    for _ in 0..300 {
        if step(&mut client, &mut server, &mut zone, &mut now)
            .iter()
            .any(|e| matches!(e, SessionEvent::RegistrationWanted))
        {
            break;
        }
    }
    assert!(client.send_registration(&oss_session::RegistrationForm {
        real_name: String::new(),
        email: "ada@example.org".into(),
        city: String::new(),
        state: String::new(),
        age: 0,
        from_home: false,
        from_work: false,
        from_school: false,
        sex: None,
    }));
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
        if zone.registration.is_some() {
            break;
        }
    }
    let (form, _) = zone.registration.expect("the form arrived");
    assert_eq!(form.email.to_str(), Some("ada@example.org"));
    assert_eq!(form.sex, 0, "no sex chosen, none claimed");
    assert_eq!(form.age, 0);
    assert_eq!(
        (form.from_home, form.from_work, form.from_school),
        (0, 0, 0)
    );
    assert!(form.real_name.to_str().is_none_or(str::is_empty));
}

/// Disconnecting at the form -- the graphical client's other way out of it,
/// as Continuum's -- tells the zone, and sends neither the form nor an arena
/// request.
#[test]
fn disconnecting_at_the_form_sends_nothing_more() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        password: "pw".into(),
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone {
        demo_data: 1,
        ..Default::default()
    };
    for _ in 0..300 {
        if step(&mut client, &mut server, &mut zone, &mut now)
            .iter()
            .any(|e| matches!(e, SessionEvent::RegistrationWanted))
        {
            break;
        }
    }
    assert!(client.registration_wanted());
    client.disconnect();
    assert!(!client.registration_wanted(), "nothing is waiting any more");
    for _ in 0..300 {
        step(&mut client, &mut server, &mut zone, &mut now);
        if zone.disconnected {
            break;
        }
    }
    assert!(zone.disconnected, "the zone was told");
    assert!(zone.registration.is_none(), "no form sent");
    assert_eq!(zone.go_arenas, 0, "and no arena asked for");
}

/// Skipping sends no form and still enters; a zone that does not ask is never
/// sent one, and the session never stops to ask.
#[test]
fn skipping_the_form_or_not_being_asked_sends_none() {
    for (demo_data, skip) in [(1, true), (0, false)] {
        let mut now = 1_000u64;
        let mut server = vie_server();
        let cfg = SessionConfig {
            password: "pw".into(),
            want_lvz: true,
            ..Default::default()
        };
        let mut client = Session::new(cfg, now, 0xBEEF);
        let mut zone = Zone {
            demo_data,
            ..Default::default()
        };
        let mut asked = false;
        for _ in 0..400 {
            let now_asked = step(&mut client, &mut server, &mut zone, &mut now)
                .iter()
                .any(|e| matches!(e, SessionEvent::RegistrationWanted));
            asked |= now_asked;
            if now_asked && skip {
                assert!(client.skip_registration());
            }
            if zone.go_arenas > 0 {
                break;
            }
        }
        assert_eq!(asked, demo_data != 0);
        assert!(zone.registration.is_none(), "no form sent");
        assert_eq!(zone.go_arenas, 1);
    }
}

/// A stand-in for the private Continuum side: it answers in the Continuum *shape*
/// without any Continuum arithmetic, so the session's plumbing can be exercised here
/// while the real implementation stays out of this repository.
#[derive(Debug)]
struct StubContinuum;

impl oss_session::ClientProfile for StubContinuum {
    fn login(&self) -> oss_session::LoginForm {
        oss_session::LoginForm::continuum(40, [0xAB; 64])
    }
    fn security(&self, c: oss_session::SecurityChallenge) -> oss_session::SecurityAnswer {
        oss_session::SecurityAnswer {
            exe_checksum: c.key ^ 0x5555_5555,
            continuum: Some((-3, c.map_crc32)),
        }
    }
}

/// The defect this guards: `send_login` and `answer_security` used to hardcode the
/// SubSpace forms, so a session using a Continuum cipher sent a 101-byte login that
/// an ASSS zone drops before authentication (`core.c` `PLogin`: the length is checked
/// against the client type the *encryption* chose, not against the type byte, and
/// `CFG_RELAX_LENGTH_CHECKS` only relaxes it to `< 165`).
///
/// Both packets now come from the profile, which is what a private implementation
/// plugs into. Nothing Continuum-era is needed to test that the plumbing reaches the
/// wire — only that the shapes are right.
#[test]
fn a_continuum_profile_reaches_the_wire_in_the_continuum_forms() {
    let mut now = 1_000u64;
    let mut server = Server::new(Config::server());
    server.add_acceptor(Box::new(VieAcceptor::default()));
    let cfg = SessionConfig {
        name: "contish".into(),
        password: "pw".into(),
        want_lvz: true,
        client: std::sync::Arc::new(StubContinuum),
        ..Default::default()
    };
    // Note the pairing: a Continuum profile over the VIE acceptor, because this
    // repository has no Continuum cipher and never will. The session logs an error
    // about exactly that -- `login_form_mismatch` -- and sends anyway, which is why
    // that check logs rather than asserting. A `debug_assert!` there would fail this
    // test, which is the only test that can exercise the Continuum forms at all.
    let mut client = Session::new(cfg, now, 0xBEEF);
    let mut zone = Zone::default();

    for _ in 0..2000 {
        now += 10;
        client.tick(now);
        while let Some(d) = client.poll_transmit() {
            server.handle_datagram(now, ADDR, &d);
        }
        server.tick(now);
        while let Some((_, ev)) = server.poll_event() {
            if let Event::Packet(p) = ev {
                zone.handle(&mut server, &p);
            }
        }
        while let Some((_, d)) = server.poll_transmit() {
            client.handle_datagram(now, &d);
        }
        while let Some(ev) = client.poll_event() {
            match &ev {
                SessionEvent::MapNeeded { .. } => client.download_map(),
                SessionEvent::FilesListed(files) => {
                    for f in files {
                        client.download_file(&f.name);
                    }
                }
                _ => {}
            }
        }
        if zone.security.is_some() {
            break;
        }
    }

    assert_eq!(zone.got_login.as_deref(), Some("contish"));
    assert_eq!(
        zone.login_wire,
        Some((oss_proto::c2s::Login::CONT_LEN, 0x24, 40)),
        "165 bytes, type 0x24, version 40 -- LEN_LOGINPACKET_CONT"
    );

    let sec = zone.security.expect("security response");
    assert_eq!(sec.exe_checksum, KEY ^ 0x5555_5555, "from the profile");
    let level = oss_formats::Level::parse(&map_bytes()).unwrap();
    let crc = checksum::map_crc32(level.tile_grid().cells());
    assert_eq!(
        sec.continuum,
        Some((-3, Some(crc))),
        "the session hands the profile the map CRC it computed, and sends the trailer"
    );
    assert!(
        oss_proto::c2s::SecurityResponse::is_continuum_len(zone.security_len.unwrap()),
        "a length a Continuum zone accepts, not the 40-byte SubSpace one"
    );
    // The parts that do not depend on the client are still the session's own work.
    assert_eq!(
        sec.settings_checksum,
        checksum::settings_checksum(KEY, &zone.settings)
    );
}

#[test]
fn logs_in_enters_arena_downloads_map_and_plays() {
    let mut now = 1_000u64;
    let mut server = Server::new(Config::server());
    server.add_acceptor(Box::new(VieAcceptor::default()));
    let cfg = SessionConfig {
        name: "tester".into(),
        password: "pw".into(),
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 0xBEEF);
    // Record the whole visit into memory, to play it back afterwards.
    let recording = Shared::default();
    client.record_to(
        Recorder::new(Box::new(recording.clone()), now, &[("player", "tester")]).unwrap(),
        now,
    );
    let mut zone = Zone::default();
    let mut events = Vec::new();
    let mut map_ready = false;
    let mut sent_chat = false;

    for _ in 0..2000 {
        now += 10;
        client.tick(now);
        while let Some(d) = client.poll_transmit() {
            server.handle_datagram(now, ADDR, &d);
        }
        server.tick(now);
        while let Some((_, ev)) = server.poll_event() {
            if let Event::Packet(p) = ev {
                zone.handle(&mut server, &p);
            }
        }
        while let Some((_, d)) = server.poll_transmit() {
            client.handle_datagram(now, &d);
        }
        while let Some(ev) = client.poll_event() {
            match &ev {
                SessionEvent::LoggedIn => {
                    // Continuum asks for the news when its checksum differs from
                    // the copy it kept; a matching copy means no request at all.
                    assert_eq!(client.news_checksum(), checksum::crc32(NEWS));
                    client.request_news_if_new(Some(b"stale news"));
                }
                SessionEvent::MapNeeded { name, .. } => {
                    assert_eq!(name, "tiny.lvl");
                    assert!(
                        !client.use_cached_map(b"stale"),
                        "wrong CRC must be rejected"
                    );
                    client.download_map();
                }
                SessionEvent::FilesListed(files) => {
                    assert_eq!(files.len(), 1);
                    assert_eq!((files[0].index, files[0].name.as_str()), (1, "art.lvz"));
                    assert!(!client.use_cached_file("art.lvz", b"stale"));
                    client.download_file("art.lvz");
                }
                SessionEvent::MapReady {
                    data, downloaded, ..
                } => {
                    assert!(downloaded);
                    assert_eq!(data, &map_bytes());
                    map_ready = true;
                }
                _ => {}
            }
            events.push(ev);
        }
        if client.state() == State::Playing && client.position_due(now) {
            let pos = OwnPosition {
                x: 8200,
                y: 8100,
                x_speed: 50,
                rotation: 10,
                energy: 1000,
                ..Default::default()
            };
            client.send_position(now, &pos);
        }
        if client.state() == State::Playing && !sent_chat {
            client.send_chat(chat_type::PUBLIC, 0, "hello zone");
            client.send_take_green(now, 512, 513, -7);
            sent_chat = true;
        }
        if zone.positions.len() >= 3
            && events
                .iter()
                .any(|e| matches!(e, SessionEvent::Chat { .. }))
            && events
                .iter()
                .any(|e| matches!(e, SessionEvent::GreenTaken { .. }))
        {
            break;
        }
    }

    assert_eq!(zone.got_login.as_deref(), Some("tester"));
    assert_eq!(
        zone.login_flags,
        Some(0),
        "an ordinary login does not ask the zone to create the account"
    );
    // ASSS drops a login whose length does not match the client type its encryption
    // chose: core.c's PLogin, LEN_LOGINPACKET_VIE.
    assert_eq!(
        zone.login_wire,
        Some((oss_proto::c2s::Login::VIE_LEN, 0x09, 134)),
        "the default profile is a SubSpace client"
    );
    assert_eq!(
        zone.security_len,
        Some(oss_proto::c2s::SecurityResponse::VIE_LEN),
        "and answers the security check in the SubSpace form"
    );
    assert!(zone.asked_for_news, "the news request went out");
    let news = events.iter().find_map(|e| match e {
        SessionEvent::News(t) => Some(t.clone()),
        _ => None,
    });
    assert_eq!(
        news.as_deref(),
        Some(String::from_utf8_lossy(NEWS).as_ref())
    );
    assert!(map_ready);
    assert_eq!(client.state(), State::Playing);
    assert_eq!(client.pid(), Some(5));
    assert_eq!(client.player(9).map(|p| p.name.as_str()), Some("other"));
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::Seeds {
            green_seed: 7,
            door_seed: 9,
            ..
        }
    )));

    let sec = zone.security.expect("security response");
    assert_eq!(
        sec.settings_checksum,
        checksum::settings_checksum(KEY, &zone.settings)
    );
    // A real SubSpace 1.34 client leaves this at zero (measured 2026-11-13 against
    // the 1998 binary); the settings and map checksums either side of it are the
    // keyed ones it really does send.
    assert_eq!(sec.exe_checksum, 0);
    let level = oss_formats::Level::parse(&map_bytes()).unwrap();
    let grid = level.tile_grid();
    assert_eq!(
        sec.map_checksum,
        checksum::map_checksum(KEY, |x, y| grid.get(x as u32, y as u32))
    );

    assert!(zone.positions.len() >= 3);
    let p = &zone.positions[0];
    assert_eq!((p.x, p.y, p.x_speed, p.rotation), (8200, 8100, 50, 10));
    // Timestamps strictly increase.
    assert!(
        zone.positions
            .windows(2)
            .all(|w| (w[1].time.wrapping_sub(w[0].time) as i32) > 0)
    );
    assert_eq!(zone.chats, vec!["hello zone".to_string()]);
    // The map first, then the LVZ, one transfer at a time.
    assert_eq!(zone.requests, vec![0, 1]);
    assert!(!client.downloads_pending());
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::FileReady { name, data, downloaded: true } if name == "art.lvz" && data == LVZ
    )));
    assert_eq!(zone.greens, vec![(512, 513, -7)]);
    assert!(events.contains(&SessionEvent::GreenTaken {
        pid: 9,
        x: 40,
        y: 41,
        prize: 3
    }));
    assert!(events.iter().any(|e| matches!(
        e,
        SessionEvent::Chat { pid: 9, name: Some(n), text, .. } if n == "other" && text == "hi tester"
    )));

    // Play the recording back: same arena, players, files and chat, and the
    // recorder's own movement shows up as position updates.
    client.flush(now);
    drop(client);
    let bytes = recording.0.lock().unwrap().clone();
    let mut player = ReplayPlayer::from_bytes(&bytes).unwrap();
    assert_eq!(player.replay.meta_value("player"), Some("tester"));
    assert_eq!(player.file("TINY.LVL"), Some(&map_bytes()[..]));
    assert_eq!(player.file("art.lvz"), Some(LVZ));
    let mut replayed = Session::playback(SessionConfig::default(), 0);
    let mut seen = Vec::new();
    let mut t = 0u32;
    while !player.finished() {
        t += 10;
        let due: Vec<_> = player.due(t).to_vec();
        for r in &due {
            replayed.feed(t as u64, r);
        }
        while let Some(ev) = replayed.poll_event() {
            if let SessionEvent::MapNeeded { name, .. } = &ev {
                assert!(replayed.use_cached_map(player.file(name).unwrap()));
            }
            if let SessionEvent::FilesListed(files) = &ev {
                for f in files {
                    assert!(replayed.use_cached_file(&f.name, player.file(&f.name).unwrap()));
                }
            }
            seen.push(ev);
        }
    }
    assert_eq!(replayed.state(), State::Playing);
    assert_eq!(replayed.pid(), Some(5));
    assert_eq!(replayed.player(9).map(|p| p.name.as_str()), Some("other"));
    assert!(
        seen.iter()
            .any(|e| matches!(e, SessionEvent::PlayerMoved(5, _)))
    );
    assert_eq!(
        replayed.me().and_then(|p| p.position).map(|p| (p.x, p.y)),
        Some((8200, 8100))
    );
    assert!(seen.iter().any(|e| matches!(
        e,
        SessionEvent::Chat { pid: 9, text, .. } if text == "hi tester"
    )));
    // The replay's clock follows the recorded server time.
    assert!(replayed.server_ticks(t as u64) > 0);
}

/// A `Write` the test can read back after the session is gone.
#[derive(Clone, Default)]
struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn rejected_login_is_reported() {
    let mut now = 0u64;
    let mut server = Server::new(Config::server());
    server.add_acceptor(Box::new(VieAcceptor::default()));
    let cfg = SessionConfig {
        password: "wrong-pw".into(),
        ..Default::default()
    };
    let mut client = Session::new(cfg, now, 1);
    let mut failed = None;
    for _ in 0..500 {
        now += 10;
        client.tick(now);
        while let Some(d) = client.poll_transmit() {
            server.handle_datagram(now, ADDR, &d);
        }
        server.tick(now);
        while let Some((_, ev)) = server.poll_event() {
            if let Event::Packet(p) = ev
                && p[0] == 0x09
            {
                let mut out = Vec::new();
                LoginResponse {
                    code: 2,
                    ..Default::default()
                }
                .encode(&mut out);
                server.send(&ADDR, &out, true);
            }
        }
        while let Some((_, d)) = server.poll_transmit() {
            client.handle_datagram(now, &d);
        }
        while let Some(ev) = client.poll_event() {
            if let SessionEvent::LoginFailed { message, .. } = ev {
                failed = Some(message);
            }
        }
        if failed.is_some() {
            break;
        }
    }
    assert!(
        failed.is_some_and(|m| m.starts_with("Wrong password")),
        "{failed:?}"
    );
}

/// A zone that answers the arena request with a redirect (S2C `0x3B`), as some
/// zones in the live list do: the session reports where to go and hangs up on
/// the first zone, instead of waiting for an arena that never comes. The login
/// to the zone it points at then carries the login id the redirect handed over,
/// and that one enters the arena as usual.
#[test]
fn a_redirect_is_followed_to_the_zone_it_names() {
    let mut now = 1_000u64;
    let mut server = vie_server();
    let cfg = SessionConfig {
        name: "tester".into(),
        password: "pw".into(),
        want_lvz: true,
        ..Default::default()
    };
    let mut client = Session::new(cfg.clone(), now, 0xBEEF);
    let mut zone = Zone {
        // 127.0.0.1 port 5001, arena "duel"; the address is written reversed.
        redirect: Some(oss_proto::s2c::Redirect {
            ip: [1, 0, 0, 127],
            port: 5001,
            arena_type: -3,
            arena: FixedStr::new(b"duel"),
            login_id: 0x55,
        }),
        ..Default::default()
    };

    let mut redirected = None;
    let mut playing = false;
    for _ in 0..300 {
        for ev in step(&mut client, &mut server, &mut zone, &mut now) {
            match ev {
                SessionEvent::Redirected { .. } => redirected = Some(ev),
                SessionEvent::Playing => playing = true,
                _ => {}
            }
        }
        if client.state() == State::Closed {
            break;
        }
    }
    assert_eq!(
        redirected,
        Some(SessionEvent::Redirected {
            server: "127.0.0.1:5001".into(),
            arena: Some("duel".into()),
            login_id: 0x55,
        })
    );
    assert!(!playing, "the first zone has no arena to play in");
    assert_eq!(zone.go_arenas, 1);
    assert_eq!(client.state(), State::Closed, "hung up on the first zone");

    // The zone it names: an ordinary one, logged in with the id handed over.
    let mut server = vie_server();
    let mut zone = Zone::default();
    let mut client = Session::new(
        SessionConfig {
            redirect_id: 0x55,
            arena: Some("duel".into()),
            ..cfg
        },
        now,
        0xF00D,
    );
    let mut playing = false;
    for _ in 0..300 {
        for ev in step(&mut client, &mut server, &mut zone, &mut now) {
            match ev {
                SessionEvent::MapNeeded { .. } => client.download_map(),
                SessionEvent::Playing => playing = true,
                _ => {}
            }
        }
        if playing {
            break;
        }
    }
    assert_eq!(zone.redirect_id, Some(0x55));
    assert!(playing, "the second zone's arena is entered");
}
