//! `oss-bot`: a headless SubSpace client for tests and load swarms.
//!
//! Connects (negotiating its encryption exactly as the graphical client does: the
//! automatic order, read from the mechanism registry by strength), logs in, enters
//! an arena, takes the settings and map (cached), answers security checks, and
//! either sits in spectator mode or flies a simulated ship around, sending
//! positions (and optionally firing). Many bots can run in one process.

use oss_session::security::{
    Identities, MechanismRegistry, SecurityMode, client_handshake, context, fingerprint,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use oss_session::map::{MapCache, default_cache_dir};
use oss_session::sim::{arena_world, own_position, weapon_for};
use oss_session::udp::UdpDriver;
use oss_session::{
    MAX_NAME, SPECTATOR, Session, SessionConfig, SessionEvent, State, chat_type, name_refusal,
};
use oss_sim::fixed::Rng;
use oss_sim::{ShipInput, World};

/// The most password characters a login carries, one byte each. The
/// client's password box stops at the same length.
const MAX_PASSWORD: usize = 31;

/// The `--help` text for the mechanisms in `mechanisms`: the words `--security`
/// accepts, and the order `auto` tries, are read from them.
fn usage(mechanisms: &MechanismRegistry) -> String {
    let security =
        oss_session::security::usage(mechanisms, "Bots do not remember server keys.", 25, 80);
    USAGE.replace("{security}", &security)
}

/// The lines the bot logs at start about its security, read from its
/// mechanisms: what it supports, weakest first, and the order `auto` tries.
fn startup_lines(mechanisms: &MechanismRegistry) -> [String; 2] {
    oss_session::security::startup_lines(mechanisms)
}

/// The `--help` text, with `{security}` for the part read from the mechanisms.
const USAGE: &str = "\
Usage: oss-bot --server <host:port> --password <pw> [options]

Options:
  --server <host:port>   Zone to connect to (required)
  --name <name>          Login name (default oss-bot; numbered when --count > 1)
  --password <pw>        Password (required: no login goes with an empty one;
                         at most 31 characters)
  --arena <name>         Arena to enter (default: any public arena)
  --ship <1-8|spec>      Ship to fly (default spec)
  --count <n>            Run n bots (default 1)
  --fly                  Fly around (needs a ship): thrust, turn and shoot at random
  --chat <text>          Say this in public chat once in the arena; :name:text
                         sends it privately to that player once they're here
  --new-user             Create the name when the zone offers to (it does not
                         know it). Without this a bot declines and disconnects.
                         Subgame forgets its accounts when the zone restarts, so a
                         bot needs this against a zone that has just come up
  --duration <secs>      Disconnect after this long (default: run until Ctrl+C)
  --map-cache <dir>      Where downloaded maps are kept
  --security <mode>      {security}
  --identity <file>      Offer an OpenSec identity key, one per bot number and
                         zone, kept in <file> (made if missing); a renamed bot
                         keeps its key
  -v, --verbose          Log every bot's events (default: bot 1 only)
  -h, --help             Show this help
  --version              Show the version and exit";

/// What the command line asks for.
enum Parsed {
    /// Run the bots with these options.
    Run(Box<Options>),
    /// `-h` / `--help`.
    Help,
    /// `--version`.
    Version,
}

/// The line `--version` prints: the program's name and version, as the first
/// line of `--help` also gives them.
fn version_line() -> String {
    format!("oss-bot {}", env!("CARGO_PKG_VERSION"))
}

struct Options {
    server: String,
    name: String,
    password: String,
    arena: Option<String>,
    ship: u8,
    count: usize,
    fly: bool,
    chat: Option<String>,
    duration: Option<Duration>,
    map_cache: Option<PathBuf>,
    verbose: bool,
    security: SecurityMode,
    identity: Option<PathBuf>,
    new_user: bool,
}

fn parse_args(
    mut args: impl Iterator<Item = String>,
    mechanisms: &MechanismRegistry,
) -> Result<Parsed, String> {
    let mut o = Options {
        server: String::new(),
        name: "oss-bot".into(),
        password: String::new(),
        arena: None,
        ship: SPECTATOR,
        count: 1,
        fly: false,
        chat: None,
        duration: None,
        map_cache: None,
        verbose: false,
        security: SecurityMode::Auto,
        identity: None,
        new_user: false,
    };
    while let Some(a) = args.next() {
        let mut value = |n: &str| args.next().ok_or_else(|| format!("{n} needs a value"));
        match a.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--version" => return Ok(Parsed::Version),
            "--server" => o.server = value("--server")?,
            "--name" => o.name = value("--name")?,
            "--password" => o.password = value("--password")?,
            "--arena" => o.arena = Some(value("--arena")?),
            "--new-user" => o.new_user = true,
            "--ship" => {
                let v = value("--ship")?;
                o.ship = if v.eq_ignore_ascii_case("spec") {
                    SPECTATOR
                } else {
                    v.parse::<u8>()
                        .ok()
                        .filter(|s| (1..=8).contains(s))
                        .ok_or("--ship must be 1-8 or spec")?
                        - 1
                }
            }
            "--count" => {
                o.count = value("--count")?
                    .parse()
                    .ok()
                    .filter(|&n| (1..=1000).contains(&n))
                    .ok_or("--count must be 1-1000")?
            }
            "--fly" => o.fly = true,
            "--security" => {
                let word = value("--security")?;
                o.security = SecurityMode::parse(&word, mechanisms).map_err(|_| {
                    format!(
                        "--security must be {}, not `{word}`",
                        oss_session::security::words(mechanisms)
                    )
                })?
            }
            "--identity" => o.identity = Some(value("--identity")?.into()),
            "--chat" => o.chat = Some(value("--chat")?),
            "--duration" => {
                let s: f64 = value("--duration")?
                    .parse()
                    .map_err(|_| "--duration must be seconds")?;
                o.duration = Some(Duration::from_secs_f64(s.max(0.0)));
            }
            "--map-cache" => o.map_cache = Some(PathBuf::from(value("--map-cache")?)),
            "-v" | "--verbose" => o.verbose = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if o.server.is_empty() {
        return Err("--server is required".into());
    }
    // No login goes with an empty password: a zone counts one as a wrong try
    // towards its lock-out, and the session refuses to send one anyway. One
    // beginning with NUL is empty to a zone too.
    if o.password.is_empty() || o.password.starts_with('\0') {
        return Err("--password is required".into());
    }
    // Nor a longer one than a login carries: the zone would check only its
    // first MAX_PASSWORD characters, so the password given would not be the
    // one tried. The client's password box stops at the same length.
    if o.password.chars().count() > MAX_PASSWORD {
        return Err(format!(
            "--password is longer than {MAX_PASSWORD} characters, the most a login can carry"
        ));
    }
    // The client's name box stops at MAX_NAME, and a zone is never sent a
    // longer name. The numbered names are checked too: the number goes on the
    // end, so the last bot's is the longest.
    let longest = if o.count > 1 {
        format!("{}{}", o.name, o.count)
    } else {
        o.name.clone()
    };
    if longest.chars().count() > MAX_NAME {
        return Err(format!(
            "the name {longest:?} is longer than {MAX_NAME} characters"
        ));
    }
    if let Some(why) = name_refusal(&o.name) {
        return Err(format!("--name: {why}"));
    }
    Ok(Parsed::Run(Box::new(o)))
}

/// One bot: a session, its socket, and (when flying) a simulation of its ship.
struct Bot {
    label: String,
    session: Session,
    driver: UdpDriver,
    loud: bool,
    map: Option<Vec<u8>>,
    green_seed: u32,
    world: Option<World>,
    rng: Rng,
    chatted: bool,
    last_step_ms: u64,
}

impl Bot {
    fn log(&self, msg: impl std::fmt::Display) {
        if self.loud {
            log::info!("[{}] {msg}", self.label);
        }
    }

    fn handle_events(&mut self, opts: &Options, cache: &MapCache) {
        while let Some(ev) = self.session.poll_event() {
            match ev {
                SessionEvent::Connected => {
                    let cipher = self.session.cipher_name().unwrap_or("?");
                    self.log(format!("connected ({cipher})"));
                }
                SessionEvent::LoginFailed {
                    message, zone_text, ..
                } => {
                    let why = zone_text.as_deref().unwrap_or(message);
                    log::warn!("[{}] login failed: {why}", self.label)
                }
                // Only reached without --new-user: with it the session says yes
                // by itself. A bot has nobody to ask, so it declines.
                SessionEvent::NewUserRequired { name, .. } => {
                    log::warn!(
                        "[{}] the zone does not know {name:?}; pass --new-user to create it",
                        self.label
                    );
                    self.session.disconnect();
                }
                // A bot fills in no forms: sending none is legal, and the zone
                // lets it in either way.
                SessionEvent::RegistrationWanted => {
                    self.log("the zone asks for a registration form; skipping it");
                    self.session.skip_registration();
                }
                SessionEvent::LoggedIn => self.log("logged in"),
                SessionEvent::EnteredArena { pid } => {
                    self.log(format_args!("entering arena as pid {pid}"))
                }
                SessionEvent::MapNeeded { name, checksum } => {
                    if cache
                        .load(&name)
                        .is_some_and(|d| self.session.use_cached_map(&d))
                    {
                        self.log(format_args!("map {name} from cache"));
                    } else {
                        self.log(format_args!("downloading map {name} (crc {checksum:08x})"));
                        self.session.download_map();
                    }
                }
                SessionEvent::MapReady {
                    name,
                    data,
                    downloaded,
                } => {
                    if downloaded && let Err(e) = cache.store(&name, &data) {
                        log::warn!("[{}] couldn't cache map {name}: {e}", self.label);
                    }
                    self.log(format_args!("map {name} ready ({} bytes)", data.len()));
                    self.map = Some(data);
                }
                SessionEvent::MapRejected { name, reason } => log::error!(
                    "[{}] map {name} {reason}; left the zone rather than answer its \
                     checks with it",
                    self.label
                ),
                SessionEvent::Refused { reason } => {
                    log::error!("[{}] {reason}; left the zone", self.label)
                }
                SessionEvent::Seeds { green_seed, .. } => self.green_seed = green_seed,
                SessionEvent::Playing => {
                    let n = self.session.players().count();
                    self.log(format_args!("in the arena with {n} player(s)"));
                    // Servers start you as a spectator; ask for the ship.
                    let current = self.session.me().map(|p| p.ship).unwrap_or(SPECTATOR);
                    if opts.ship != SPECTATOR && current != opts.ship {
                        self.session.set_ship(opts.ship);
                    } else if opts.fly && opts.ship != SPECTATOR {
                        self.start_flying(opts.ship);
                    }
                }
                SessionEvent::PlayerEntered(pid) => {
                    if let Some(p) = self.session.player(pid) {
                        self.log(format_args!(
                            "{} entered (ship {}, freq {})",
                            p.name,
                            p.ship + 1,
                            p.freq
                        ));
                    }
                }
                SessionEvent::PlayerLeft(pid) => self.log(format_args!("pid {pid} left")),
                SessionEvent::ShipChanged { pid, ship, freq }
                    if Some(pid) == self.session.pid() =>
                {
                    self.log(format_args!("now in ship {} on freq {freq}", ship + 1));
                    if opts.fly && ship != SPECTATOR && self.world.is_none() {
                        self.start_flying(ship);
                    }
                }
                SessionEvent::Chat {
                    kind, name, text, ..
                } => {
                    let who = name.unwrap_or_default();
                    self.log(format_args!("chat({kind}) {who}> {text}"));
                }
                SessionEvent::Kill { killer, killed, .. } => {
                    self.log(format_args!("{killer} killed {killed}"))
                }
                SessionEvent::ShipReset => {
                    if let Some(w) = self.world.as_mut()
                        && !w.ships.is_empty()
                    {
                        w.respawn(0);
                    }
                }
                SessionEvent::Closed(reason) => {
                    log::warn!("[{}] disconnected: {reason:?}", self.label)
                }
                // The session has already hung up. A bot is pointed at one zone
                // on purpose, so it says where it was sent rather than going.
                SessionEvent::Redirected { server, arena, .. } => log::warn!(
                    "[{}] the zone redirects to {server}{}; run again with --server {server}",
                    self.label,
                    arena.map(|a| format!(", arena {a:?}")).unwrap_or_default()
                ),
                _ => {}
            }
        }
    }

    fn start_flying(&mut self, ship: u8) {
        let (Some(map), Some(settings)) = (self.map.as_ref(), self.session.settings()) else {
            return;
        };
        let (mut world, _) = arena_world(map, settings, self.green_seed);
        world.prize_seed = self.green_seed;
        let pid = self.session.pid().unwrap_or(0) as u16;
        let freq = self.session.me().map(|p| p.freq).unwrap_or(0) as u16;
        world.add_ship(pid, ship, freq);
        self.world = Some(world);
    }

    /// Advances the simulated ship to `now` and sends positions/weapons.
    fn fly(&mut self, now: u64) {
        let Some(world) = self.world.as_mut() else {
            return;
        };
        let mut fired = None;
        while self.last_step_ms + 10 <= now {
            self.last_step_ms += 10;
            // Random walk: mostly thrust, turn in bursts, shoot now and then.
            let r = self.rng.next_u32();
            let t = world.tick;
            let input = ShipInput {
                forward: t % 400 < 300,
                left: (t / 150) % 3 == 0,
                right: (t / 150) % 3 == 1,
                gun: r.is_multiple_of(40),
                bomb: r % 600 == 1,
                afterburner: t % 1000 < 100,
                ..Default::default()
            };
            for ev in world.step(&[input]) {
                if fired.is_none() {
                    fired = weapon_for(&ev, &world.ships[0]);
                }
            }
        }
        let ship = &world.ships[0];
        if fired.is_some() || self.session.position_due(now) {
            let pos = own_position(ship, fired);
            self.session.send_position(now, &pos);
        }
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mechanisms = MechanismRegistry::builtin();
    let opts = match parse_args(std::env::args().skip(1), &mechanisms) {
        Ok(Parsed::Run(o)) => *o,
        Ok(Parsed::Help) => {
            println!("{}\n\n{}", version_line(), usage(&mechanisms));
            return;
        }
        Ok(Parsed::Version) => {
            println!("{}", version_line());
            return;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{}", usage(&mechanisms));
            std::process::exit(2);
        }
    };
    for line in startup_lines(&mechanisms) {
        log::info!("{line}");
    }
    let cache = MapCache::new(
        opts.map_cache
            .clone()
            .unwrap_or_else(|| default_cache_dir(&opts.server)),
    );

    let mut bots = Vec::new();
    for i in 0..opts.count {
        let name = if opts.count > 1 {
            format!("{}{}", opts.name, i + 1)
        } else {
            opts.name.clone()
        };
        let driver = match UdpDriver::connect(&opts.server) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("error: {}: {e}", opts.server);
                std::process::exit(1);
            }
        };
        let cfg = SessionConfig {
            name: name.clone(),
            password: opts.password.clone(),
            arena: opts.arena.clone(),
            ship: opts.ship,
            machine_id: bot_machine_id(i),
            new_user: opts.new_user,
            ..Default::default()
        };
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(1)
            .wrapping_add(i as u32 * 7919);
        // One identity per bot number and zone, kept across runs and renames.
        let identity = opts.identity.as_deref().map(|path| {
            let id = Identities::load(path)
                .for_server(&format!("bot{}@{}", i + 1, opts.server))
                .unwrap_or_else(|e| {
                    eprintln!("error: {}: {e}", path.display());
                    std::process::exit(1);
                });
            if i == 0 || opts.verbose {
                println!("[{name}] identity {}", fingerprint(&id.public()));
            }
            id
        });
        // Bots remember no server keys, so nothing is pinned.
        let negotiation =
            match client_handshake(&mechanisms, &opts.security, &context(seed, None, identity)) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("error: --security {}: {e}", opts.security);
                    std::process::exit(2);
                }
            };
        let session = Session::with_negotiation(cfg, driver.now_ms(), negotiation);
        bots.push(Bot {
            label: name,
            session,
            driver,
            loud: i == 0 || opts.verbose,
            map: None,
            green_seed: 0,
            world: None,
            rng: Rng::new(seed | 1),
            chatted: false,
            last_step_ms: 0,
        });
    }
    log::info!("{} bot(s) connecting to {}", bots.len(), opts.server);

    let start = Instant::now();
    loop {
        let mut open = 0;
        for bot in &mut bots {
            if bot.session.state() == State::Closed {
                continue;
            }
            open += 1;
            if let Err(e) = bot.driver.pump(&mut bot.session) {
                log::warn!("[{}] socket error: {e}", bot.label);
                bot.session.disconnect();
            }
            bot.handle_events(&opts, &cache);
            let now = bot.driver.now_ms();
            if bot.world.is_none() {
                bot.last_step_ms = now;
            }
            if bot.session.state() == State::Playing {
                if let Some(text) = opts.chat.as_ref().filter(|_| !bot.chatted) {
                    match private_chat(text) {
                        // :name:text waits until that player is in the arena.
                        Some((to, msg)) => {
                            let pid = bot
                                .session
                                .players()
                                .find(|p| p.name.eq_ignore_ascii_case(to))
                                .map(|p| p.pid);
                            if let Some(pid) = pid {
                                bot.session.send_chat(chat_type::PRIVATE, pid, msg);
                                bot.chatted = true;
                            }
                        }
                        None => {
                            bot.session.send_chat(chat_type::PUBLIC, 0, text);
                            bot.chatted = true;
                        }
                    }
                }
                if bot.world.is_some() {
                    bot.fly(now);
                } else if bot.session.position_due(now) {
                    // Spectators still report in so the server knows they're alive.
                    bot.session.send_position(now, &Default::default());
                }
            }
            let _ = bot.driver.send_pending(&mut bot.session);
        }
        if open == 0 {
            log::info!("all bots disconnected");
            break;
        }
        if opts.duration.is_some_and(|d| start.elapsed() >= d) {
            for bot in &mut bots {
                bot.session.disconnect();
                let _ = bot.driver.send_pending(&mut bot.session);
            }
            log::info!("time is up; disconnected");
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `:name:text` → (name, text), Continuum's private-message syntax.
/// Bot `i`'s machine id: one of its own, so a zone can tell the bots of a
/// swarm apart and a ban on one does not reach the rest. Not the computer's,
/// which every bot would otherwise share.
fn bot_machine_id(i: usize) -> u32 {
    0x0B07_0000 + i as u32
}

fn private_chat(text: &str) -> Option<(&str, &str)> {
    let (to, msg) = text.strip_prefix(':')?.split_once(':')?;
    (!to.is_empty()).then_some((to, msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_bot_keeps_its_own_machine_id() {
        assert_eq!(bot_machine_id(0), 0x0B07_0000);
        assert_eq!(bot_machine_id(1), 0x0B07_0001);
        assert_eq!(bot_machine_id(41), 0x0B07_0029);
    }

    use oss_session::security::{Era, MechanismInUse};
    use oss_session::test_zone::dummy_mechanism;

    /// `s` with an invented password when it has none: every run needs one.
    fn with_password(s: &str) -> String {
        if s.contains("--password") {
            s.to_string()
        } else {
            format!("{s} --password pw-for-tests")
        }
    }

    fn parse(s: &str) -> Result<Option<Options>, String> {
        match parse_args(
            with_password(s).split_whitespace().map(String::from),
            &MechanismRegistry::builtin(),
        )? {
            Parsed::Run(o) => Ok(Some(*o)),
            Parsed::Help | Parsed::Version => Ok(None),
        }
    }

    impl Parsed {
        /// The options to run with, where the line asks to run.
        fn options(self) -> Options {
            match self {
                Parsed::Run(o) => *o,
                Parsed::Help | Parsed::Version => panic!("the help or the version, not a run"),
            }
        }
    }

    /// What `s` asks for, by name, or `None` for a command-line error.
    fn asks(s: &str) -> Option<&'static str> {
        match parse_args(
            with_password(s).split_whitespace().map(String::from),
            &MechanismRegistry::builtin(),
        ) {
            Ok(Parsed::Run(_)) => Some("run"),
            Ok(Parsed::Help) => Some("help"),
            Ok(Parsed::Version) => Some("version"),
            Err(_) => None,
        }
    }

    /// `--version` is the version, wherever it comes on the line, as `--help`
    /// is the help; the help lists it.
    #[test]
    fn version_is_its_own_answer() {
        assert_eq!(asks("--version"), Some("version"));
        assert_eq!(asks("--server x:1 --version"), Some("version"));
        assert_eq!(asks("--help"), Some("help"));
        assert_eq!(asks("--server x:1"), Some("run"));
        assert_eq!(
            version_line(),
            format!("oss-bot {}", env!("CARGO_PKG_VERSION"))
        );
        assert!(usage(&MechanismRegistry::builtin()).contains("\n  --version "));
    }

    /// A bot's name is held to the client's 23 characters, numbered names
    /// included: the number goes on the end, so ten bots of a 22-character
    /// name would end with a 24-character one.
    #[test]
    fn a_name_longer_than_23_characters_is_refused() {
        let o = parse("--server x:1 --name Abcdefghijklmnopqrs1234")
            .unwrap()
            .unwrap();
        assert_eq!(o.name, "Abcdefghijklmnopqrs1234");
        assert!(parse("--server x:1 --name Abcdefghijklmnopqrs12345").is_err());
        assert!(
            parse("--server x:1 --name Abcdefghijklmnopqrs123 --count 9")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            parse("--server x:1 --name a:b").err().as_deref(),
            Some("--name: Player name cannot contain a colon.")
        );
        assert_eq!(
            parse("--server x:1 --name Abcdefghijklmnopqrs123 --count 10")
                .err()
                .as_deref(),
            Some("the name \"Abcdefghijklmnopqrs12310\" is longer than 23 characters")
        );
    }

    /// The bot negotiates exactly as the client does: `auto` unless told
    /// otherwise, the order read from its mechanisms by strength, so a
    /// mechanism of middle strength lands between OpenSecurity and Subspace.
    /// Naming one mechanism still works.
    #[test]
    fn the_default_is_the_automatic_order_as_in_the_client() {
        let o = parse("--server x:1").unwrap().unwrap();
        assert_eq!(o.security, SecurityMode::Auto);

        let mut mechanisms = MechanismRegistry::builtin();
        mechanisms
            .register(dummy_mechanism(
                "middle@example.org",
                "Middle",
                Era::Modern,
                2000,
            ))
            .unwrap();
        let o = parse_args(
            ["--server", "x:1", "--password", "pw-for-tests"]
                .into_iter()
                .map(String::from),
            &mechanisms,
        )
        .unwrap()
        .options();
        let negotiation =
            client_handshake(&mechanisms, &o.security, &context(1, None, None)).unwrap();
        let MechanismInUse::Automatic(progress) = negotiation.mechanism else {
            panic!("the automatic order")
        };
        let rungs: Vec<&str> = progress.rungs().map(|id| id.as_str()).collect();
        assert_eq!(rungs, ["opensec", "middle@example.org", "vie"]);
        assert_eq!(
            startup_lines(&mechanisms)[1],
            "Automatic order: OpenSecurity, then Middle, then Subspace"
        );

        // By name, the old default among them.
        for word in ["vie", "middle@example.org", "none", "OPENSEC"] {
            let o = parse_args(
                [
                    "--server",
                    "x:1",
                    "--password",
                    "pw-for-tests",
                    "--security",
                    word,
                ]
                .into_iter()
                .map(String::from),
                &mechanisms,
            )
            .unwrap()
            .options();
            let negotiation =
                client_handshake(&mechanisms, &o.security, &context(1, None, None)).unwrap();
            assert_eq!(
                negotiation.mechanism.id().map(|id| id.as_str()),
                Some(word.to_ascii_lowercase().as_str())
            );
        }
        assert_eq!(
            parse("--server x:1 --security middle@example.org").err(),
            Some(
                "--security must be auto, none, vie or opensec, not `middle@example.org`"
                    .to_owned()
            )
        );
    }

    /// The start-up lines, exactly, and the help read from the same mechanisms.
    #[test]
    fn the_start_up_lines_and_help_come_from_the_mechanisms() {
        let builtin = MechanismRegistry::builtin();
        assert_eq!(
            startup_lines(&builtin),
            [
                "Mechanisms supported: None, Subspace, OpenSecurity",
                "Automatic order: OpenSecurity, then Subspace",
            ]
        );
        let help = usage(&builtin);
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(
                "--security <mode> auto (the default) tries the automatic order, \
                 OpenSecurity, then Subspace,"
            ),
            "{help}"
        );
        assert!(
            flat.contains("Or name one mechanism: none, vie or opensec."),
            "{help}"
        );
        assert!(!help.contains("{security}"));
        // The lines written for `--security` fit, each after the first indented
        // under the option's description.
        let security: Vec<&str> = help
            .lines()
            .skip_while(|l| !l.starts_with("  --security"))
            .take_while(|l| !l.starts_with("  --identity"))
            .collect();
        assert!(security.len() > 1, "{help}");
        for line in &security {
            assert!(line.len() <= 80, "{line:?}");
        }
        for line in &security[1..] {
            assert!(line.starts_with(&" ".repeat(25)), "{line:?}");
        }

        let mut more = MechanismRegistry::builtin();
        more.register(dummy_mechanism(
            "middle@example.org",
            "Middle",
            Era::Modern,
            2000,
        ))
        .unwrap();
        assert_eq!(
            startup_lines(&more)[0],
            "Mechanisms supported: None, Subspace, Middle, OpenSecurity"
        );
        assert!(usage(&more).contains("middle@example.org"));
    }

    #[test]
    fn parses_options() {
        let o = parse("--server 127.0.0.1:5000 --ship 3 --count 20 --fly --duration 1.5")
            .unwrap()
            .unwrap();
        assert_eq!((o.ship, o.count, o.fly), (2, 20, true));
        assert_eq!(o.duration, Some(Duration::from_millis(1500)));
        assert_eq!(
            parse("--server x:1 --ship spec").unwrap().unwrap().ship,
            SPECTATOR
        );
        assert!(parse("--ship 2").is_err());
        assert!(parse("--server x:1 --ship 9").is_err());
        assert!(parse("--help").unwrap().is_none());
    }

    /// No password, or an empty one, is a command-line error: the bot exits
    /// at once and sends nothing.
    #[test]
    fn a_password_is_required() {
        for line in ["--server x:1", "--server x:1 --name Bot"] {
            let bare = parse_args(
                line.split_whitespace().map(String::from),
                &MechanismRegistry::builtin(),
            );
            assert_eq!(bare.err().as_deref(), Some("--password is required"));
        }
        let empty = parse_args(
            ["--server", "x:1", "--password", ""]
                .into_iter()
                .map(String::from),
            &MechanismRegistry::builtin(),
        );
        assert_eq!(empty.err().as_deref(), Some("--password is required"));
        assert!(parse("--server x:1 --password pw").unwrap().is_some());
        assert!(USAGE.contains("--password <pw>        Password (required"));
    }

    /// A password longer than a login carries is a command-line error too,
    /// rather than one the zone would check only the start of.
    #[test]
    fn a_password_longer_than_a_login_carries_is_refused() {
        let fits = "p".repeat(MAX_PASSWORD);
        let o = parse(&format!("--server x:1 --password {fits}"))
            .unwrap()
            .expect("options");
        assert_eq!(o.password, fits);
        let long = "p".repeat(MAX_PASSWORD + 1);
        let e = parse(&format!("--server x:1 --password {long}")).err();
        assert_eq!(
            e.as_deref(),
            Some("--password is longer than 31 characters, the most a login can carry")
        );
        assert!(USAGE.contains("at most 31 characters"));
    }

    #[test]
    fn private_chat_syntax() {
        assert_eq!(private_chat(":Bob:?ban -t 5"), Some(("Bob", "?ban -t 5")));
        assert_eq!(private_chat("hello :there:"), None);
        assert_eq!(private_chat("::x"), None);
        let o = parse("--server x:1 --identity ids.txt").unwrap().unwrap();
        assert_eq!(o.identity, Some(PathBuf::from("ids.txt")));
    }
}
