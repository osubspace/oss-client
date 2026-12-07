//! The command line: the options the binary takes, and the settings file behind
//! them.
//!
//! [`options`] is the whole of it -- parse the arguments, read the settings file,
//! and hand back an [`crate::Options`] ready for [`crate::run`]. The binary in
//! this crate is a dozen lines on top of it, and a build outside this repository
//! can be the same, with [`options_with`] (see the crate documentation).

use std::path::PathBuf;

use oss_session::security::{MechanismRegistry, SecurityMode};

use crate::game::online::{ServerOptions, Supplied};
use crate::{app, config, game};

/// The `--help` text for the mechanisms in `mechanisms`: the words
/// `--security` accepts, and the order `auto` tries, are read from them.
pub fn usage(mechanisms: &MechanismRegistry) -> String {
    let security = oss_session::security::usage(mechanisms, SECURITY_NOTES, 28, 80);
    USAGE.replace("{security}", &security)
}

/// What the client says about `--security` that the bot does not.
const SECURITY_NOTES: &str = "With a server's key on record (known_servers.txt), \
     auto uses that key's mechanism alone and never steps down from it; a mechanism \
     named here wins over the key. The settings file's [network] security takes the \
     same words.";

/// The `--help` text, with `{security}` for the part read from the mechanisms.
const USAGE: &str = "\
Usage: oss-client [options]                (login screen)
       oss-client --server <host:port> --name <name> [options]
       oss-client --sandbox [map.lvl] [options]

Play online:
  --server <host:port>      Zone to join
  --name <name>             Player name (default: from the settings file)
  --password <pw>           Password. Without it, the start-up screen opens
                            filled in, with the password saved for this name in
                            the box (whichever zone it was saved at), and waits
                            for Enter; with none saved, you type it. An empty
                            password is refused: the client never sends one.
                            At most 31 characters, the most a login carries
  --arena <name>            Arena to enter (default: any public arena). A
                            number is that public arena, as ?go reads it
  --new-user                Accepted and ignored: when a zone offers to create
                            a name it does not know, the client always asks in
                            a box first, with the name in it
  --ship <1-8|spec>         Ship to enter in (default spec online, 1 offline)
  --freq <n>                Team to join (in game: type =n)
  --follow <name>           Spectate, following this player
  --attach <name>           Attach to this teammate as a turret once in play
  --record <file.ossr>      Record the visit to a replay file. The login's
                            password, the words after a chat command that can
                            carry one (?password=, ?squadjoin=, ?passwd and
                            the like) and the registration form are replaced
                            with a marker. Chat and player names are kept, so
                            read a recording before sharing it

Watch a replay:
  --replay <file.ossr>      Play a recording back (spectating, following its player)

Play offline:
  --sandbox [map.lvl]       Fly around a map (default: a built-in arena) with stock
                            settings

Options:
  --assets-dir <dir>        Graphics/sounds that override the bundled ones
                            (also OSS_ASSETS_DIR); may hold only some files
  --continuum-dir <dir>     Take graphics/sounds from a Continuum install
                            (also OSS_CONTINUUM_DIR)
  --lvz <file.lvz>          Show an LVZ file, offline or in a zone (repeatable)
  --scale <n>               Pixel scale, 1 to 8 in quarters: 1, 1.25, 1.5 ...
                            (default: from the display's scaling)
  --middle-scales <look>    At a middle scale (1.25, 1.5 ...): sharp, every game
                            pixel the same width with its edges blended
                            (default), or nearest, as before
  --vsync                   Cap frame rate to the display refresh
  --fullscreen              Borderless fullscreen
  --mute                    No sound
  --blink-log               Log every flag or prize that stops being drawn and
                            is drawn again within ten seconds, with what went on
                            in between, to the log and to blink-log.txt beside
                            the settings file (also [debug] blink_log = yes)
  --settings                Open the settings window at start (sandbox). It
                            reads --press and --click like every other screen:
                            Tab, the arrows, Enter, Ctrl+S (--hold ControlLeft
                            with --press KeyS) and Esc
  --screen <menu|helpN>     Open the menu, or help page N, at start (testing)
  --press <secs>:<key>      Press this key <secs> in, by its settings-file name
                            (Enter, Tab, KeyQ, ArrowDown...; a key that types a
                            character types it, so this drives the menu, the chat
                            line, the form and the settings window; repeatable;
                            testing)
  --hold <secs>:<key>:<for> Hold that key for <for> seconds, repeating it the way
                            a keyboard does (thrust, guns; repeatable; testing)
  --click <secs>:<x>,<y>    Click at that point <secs> in, in UI pixels (screen
                            pixels over the pixel scale) from the top-left: the
                            start-up screen, a box the zone asks you to answer,
                            the Esc menu or the settings window (repeatable;
                            testing)
  --drag <secs>:<x>,<y>:<x>,<y>
                            Press at the first point, move to the second and
                            let go, <secs> in, in the same units (repeatable;
                            testing)
  --directory <host:port>   A directory server for the start-up screen's zone list
                            (repeatable; adds to the settings file's)
  --zones                   Start with the zone list selected
  --security <mode>         {security}
  --config <file>           Settings file, which must already exist; only the
                            default is written for you (oss-client.ini in the
                            user's settings folder)
  --screenshot <file.png>   Save a frame after 2 seconds, then exit (testing)
  --screenshot-at <secs>    When to take that screenshot
  --quit-at <secs>          Leave after this many seconds (testing; with
                            OSS_PERF set, prints the frame-time distribution)
  --autopilot               Fly and shoot automatically (testing)
  --bench <WxH>             With --replay or --sandbox: draw the game at this
                            size with no window, on a fixed clock, and print how
                            long each stage of a frame took (testing)
  --bench-fps <n>           Frames a second of game time to draw (default 300)
  --bench-from <secs>       Run this far into the arena before timing frames
  --bench-for <secs>        Time this many seconds (default: to the end of the
                            replay; 20 in the sandbox)
  --bench-shots <dir>       Also save a frame every --bench-every seconds
                            (default 10) and log a hash of its pixels
  --send <secs>:<line>      Type this line in game <secs> after the arena loads,
                            as if you had typed it (repeatable; testing)
  -h, --help                Show this help
  --version                 Show the version and exit (given on its own)";

/// The line `--version` prints: the program's name and version, as the first
/// line of `--help` also gives them.
pub fn version_line() -> String {
    format!("oss-client {}", env!("CARGO_PKG_VERSION"))
}

/// Whether `args` (the command line without the program name) asks for the
/// version: `--version`, given on its own. The answer comes before
/// [`options`], so the settings file is not read and nothing starts.
/// `--version` among other options is refused by [`options`] instead.
pub fn asks_for_version(args: &[String]) -> bool {
    matches!(args, [only] if only == "--version")
}

/// The client's log filter, as the binary in this crate sets it up. A build
/// outside this repository can call this or set up `env_logger` its own way.
///
/// The lines are written to the error output by a thread of their own, so a
/// console that holds its writes never holds the game; [`crate::flush_logging`]
/// waits for them. A panic waits for them before it reports itself.
pub fn init_logging() {
    let mut logger = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,wgpu_core=warn,wgpu_hal=off,naga=warn"),
    );
    // Colours as env_logger would choose them for the error output itself:
    // `RUST_LOG_STYLE` if it says, otherwise whatever the terminal there takes.
    // The logger always writes them; the thread's stream keeps or strips them.
    let colors = match std::env::var("RUST_LOG_STYLE").as_deref() {
        Ok("always") => anstream::ColorChoice::Always,
        Ok("never") => anstream::ColorChoice::Never,
        _ => anstream::ColorChoice::Auto,
    };
    if let Some(pipe) = crate::log_thread::start(colors) {
        logger
            .target(env_logger::Target::Pipe(Box::new(pipe)))
            .write_style(env_logger::WriteStyle::Always);
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            crate::log_thread::flush();
            report(info);
        }));
    }
    // The password store's libraries log the credentials they handle. What they
    // print is theirs to change, so they print nothing here at any log level.
    for module in oss_credstore::QUIET_MODULES {
        logger.filter_module(module, log::LevelFilter::Off);
    }
    logger.init();
}

/// The options `args` (the command line without the program name) asks for, with
/// the settings file filled in behind them, or `None` for `--help`.
///
/// This is what the binary in this crate does before [`crate::run`], and the first
/// half of what any other binary on this library has to do. It is
/// [`options_with`] and this repository's own mechanisms and client.
pub fn options(args: impl Iterator<Item = String>) -> Result<Option<app::Options>, String> {
    options_with(args, Supplied::default())
}

/// [`options`], for a build that supplies mechanisms or a client of its own.
///
/// The mechanisms are registered in `supplied` **before** the arguments are read,
/// because they decide what `--security` and the settings file accept: a
/// registered mechanism is a word both take, it is in the automatic order at its
/// place by strength, and [`usage`] lists it. `supplied` ends up in
/// [`crate::Options::supplied`].
pub fn options_with(
    args: impl Iterator<Item = String>,
    supplied: Supplied,
) -> Result<Option<app::Options>, String> {
    let Some(mut opts) = parse_args(args, &supplied.mechanisms)? else {
        return Ok(None);
    };
    opts.supplied = supplied;
    apply_config(&mut opts)?;
    Ok(Some(opts))
}

pub(crate) fn parse_args(
    args: impl Iterator<Item = String>,
    mechanisms: &MechanismRegistry,
) -> Result<Option<app::Options>, String> {
    let mut map = None;
    let mut server = None;
    let mut name = None;
    let mut password: Option<String> = None;
    let mut arena = None;
    let mut new_user = false;
    let mut ship: Option<u8> = None;
    let mut freq: Option<i16> = None;
    let mut continuum_dir = None;
    let mut assets_dir = None;
    let mut sandbox = false;
    let mut scale = None;
    let mut vsync = false;
    let mut middle_scales = None;
    let mut fullscreen = false;
    let mut screenshot = None;
    let mut screenshot_at = 2.0f32;
    let mut quit_at: Option<f32> = None;
    let mut autopilot = false;
    let mut send: Vec<(f32, String)> = Vec::new();
    let mut mute = false;
    let mut blink_log = false;
    let mut config = None;
    let mut lvz = Vec::new();
    let mut follow = None;
    let mut attach = None;
    let mut record = None;
    let mut replay = None;
    let mut open_settings = false;
    let mut open_screen = None;
    let mut press: Vec<app::ScriptedKey> = Vec::new();
    let mut pointer: Vec<app::ScriptedPoint> = Vec::new();
    let mut directories = Vec::new();
    let mut open_zones = false;
    let mut security = None;
    let mut bench_size = None;
    let mut bench = crate::bench::Bench::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--version" => return Err("--version is given on its own".into()),
            "--sandbox" => {
                sandbox = true;
                if args.peek().is_some_and(|a| !a.starts_with("--")) {
                    map = args.next().map(PathBuf::from);
                }
            }
            "--assets-dir" => assets_dir = Some(PathBuf::from(value("--assets-dir")?)),
            "--server" => server = Some(value("--server")?),
            "--name" => name = Some(name_fits(value("--name")?, "--name")?),
            "--password" => {
                let pw = value("--password")?;
                // The client never sends an empty password: a zone counts one
                // as a wrong try towards its lock-out.
                if pw.is_empty() {
                    return Err(
                        "--password cannot be empty: the client never sends an empty password"
                            .into(),
                    );
                }
                // Nor a longer one than a login carries: the zone would check
                // only its first 31 characters, so the password typed would
                // not be the one tried.
                if pw.chars().count() > crate::game::login::MAX_PASSWORD {
                    return Err(format!(
                        "--password is longer than {} characters, the most a login can carry",
                        crate::game::login::MAX_PASSWORD
                    ));
                }
                password = Some(pw);
            }
            "--arena" => arena = Some(value("--arena")?),
            "--new-user" => new_user = true,
            "--freq" => {
                freq = Some(
                    value("--freq")?
                        .parse::<i16>()
                        .ok()
                        .filter(|f| *f >= 0)
                        .ok_or("--freq must be 0 or more")?,
                )
            }
            "--continuum-dir" => continuum_dir = Some(PathBuf::from(value("--continuum-dir")?)),
            "--ship" => {
                let v = value("--ship")?;
                ship = Some(if v.eq_ignore_ascii_case("spec") {
                    oss_session::SPECTATOR
                } else {
                    v.parse::<u8>()
                        .ok()
                        .filter(|s| (1..=8).contains(s))
                        .ok_or("--ship must be 1-8 or spec")?
                        - 1
                })
            }
            "--scale" => {
                scale = Some(
                    value("--scale")?
                        .parse::<f32>()
                        .ok()
                        .map(config::to_quarter)
                        .filter(|s| (1.0..=config::SCALE_MAX).contains(s))
                        .ok_or("--scale must be 1-8, in quarters (1, 1.25, 1.5 ...)")?,
                )
            }
            "--vsync" => vsync = true,
            "--middle-scales" => {
                middle_scales = Some(
                    config::MiddleScales::from_name(&value("--middle-scales")?)
                        .ok_or("--middle-scales must be sharp or nearest")?,
                )
            }
            "--fullscreen" => fullscreen = true,
            "--screenshot" => screenshot = Some(PathBuf::from(value("--screenshot")?)),
            "--screenshot-at" => {
                screenshot_at = value("--screenshot-at")?
                    .parse::<f32>()
                    .ok()
                    .filter(|s| (0.0..=600.0).contains(s))
                    .ok_or("--screenshot-at must be 0-600 seconds")?
            }
            "--quit-at" => {
                quit_at = Some(
                    value("--quit-at")?
                        .parse::<f32>()
                        .ok()
                        .filter(|s| (0.0..=3600.0).contains(s))
                        .ok_or("--quit-at must be 0-3600 seconds")?,
                )
            }
            "--autopilot" => autopilot = true,
            "--send" => {
                let v = value("--send")?;
                let (secs, line) = v
                    .split_once(':')
                    .ok_or("--send takes <secs>:<line>, e.g. 5:?go twobase")?;
                let at: f32 = secs
                    .trim()
                    .parse()
                    .map_err(|_| format!("--send: {secs:?} isn't a number of seconds"))?;
                send.push((at, line.to_string()));
            }
            "--mute" => mute = true,
            "--blink-log" => blink_log = true,
            "--config" => config = Some(PathBuf::from(value("--config")?)),
            "--lvz" => lvz.push(PathBuf::from(value("--lvz")?)),
            "--follow" => follow = Some(value("--follow")?),
            "--attach" => attach = Some(value("--attach")?),
            "--record" => record = Some(PathBuf::from(value("--record")?)),
            "--replay" => replay = Some(PathBuf::from(value("--replay")?)),
            "--bench" => {
                bench_size = Some(
                    crate::bench::parse_size(&value("--bench")?)
                        .ok_or("--bench needs <width>x<height>, e.g. 1920x1080")?,
                );
            }
            "--bench-fps" => {
                bench.fps = value("--bench-fps")?
                    .parse()
                    .ok()
                    .filter(|n| (1..=10_000).contains(n))
                    .ok_or("--bench-fps must be 1-10000")?;
            }
            "--bench-from" => bench.from = secs_value("--bench-from", &value("--bench-from")?)?,
            "--bench-for" => bench.secs = Some(secs_value("--bench-for", &value("--bench-for")?)?),
            "--bench-shots" => bench.shots = Some(PathBuf::from(value("--bench-shots")?)),
            "--bench-every" => {
                bench.shot_every = secs_value("--bench-every", &value("--bench-every")?)?.max(0.01)
            }
            "--settings" => open_settings = true,
            "--press" => {
                let arg = value("--press")?;
                let (at, key) = scripted_key("--press", &arg)?;
                // A tap: down and up in the same frame, which is what an
                // edge-triggered screen looks at.
                press.push(app::ScriptedKey {
                    at,
                    key,
                    what: app::ScriptedEdge::Down,
                });
                press.push(app::ScriptedKey {
                    at,
                    key,
                    what: app::ScriptedEdge::Up,
                });
            }
            "--hold" => {
                let arg = value("--hold")?;
                let (rest, secs) = arg
                    .rsplit_once(':')
                    .ok_or("--hold needs <seconds>:<key>:<seconds>, e.g. 3:ArrowUp:2")?;
                let secs: f32 = secs
                    .trim()
                    .parse()
                    .map_err(|_| "--hold needs <seconds>:<key>:<seconds>, e.g. 3:ArrowUp:2")?;
                // NaN named rather than reached by negating the comparison: a
                // hold of "nan" seconds would otherwise schedule a key that
                // never comes up.
                if secs.is_nan() || secs <= 0.0 {
                    return Err("--hold needs a duration above zero".into());
                }
                let (at, key) = scripted_key("--hold", rest)?;
                press.extend(app::hold_events(at, key, secs));
            }
            "--click" => {
                let arg = value("--click")?;
                let bad = || "--click needs <seconds>:<x>,<y>, e.g. 3:640,520".to_string();
                let (at, at_xy) = arg.split_once(':').ok_or_else(bad)?;
                let (cx, cy) = at_xy.split_once(',').ok_or_else(bad)?;
                let at: f32 = at.trim().parse().map_err(|_| bad())?;
                let cx: f32 = cx.trim().parse().map_err(|_| bad())?;
                let cy: f32 = cy.trim().parse().map_err(|_| bad())?;
                // A press and a release at the same instant: a tap, which is
                // what a click-sensed thing reads.
                for what in [app::PointerEdge::Press, app::PointerEdge::Release] {
                    pointer.push(app::ScriptedPoint {
                        at,
                        x: cx,
                        y: cy,
                        what,
                    });
                }
            }
            "--drag" => {
                let arg = value("--drag")?;
                let bad =
                    || "--drag needs <seconds>:<x>,<y>:<x>,<y>, e.g. 3:408,286:460,286".to_string();
                let point = |s: &str| -> Result<(f32, f32), String> {
                    let (x, y) = s.split_once(',').ok_or_else(bad)?;
                    let x: f32 = x.trim().parse().map_err(|_| bad())?;
                    let y: f32 = y.trim().parse().map_err(|_| bad())?;
                    Ok((x, y))
                };
                let mut parts = arg.split(':');
                let (at, from, to) = match (parts.next(), parts.next(), parts.next(), parts.next())
                {
                    (Some(at), Some(from), Some(to), None) => (at, from, to),
                    _ => return Err(bad()),
                };
                let at: f32 = at.trim().parse().map_err(|_| bad())?;
                let (x1, y1) = point(from)?;
                let (x2, y2) = point(to)?;
                // Three frames apart, which is what makes this a drag rather
                // than a click: something drag-sensed reads the pointer where
                // it is while the button is down.
                pointer.push(app::ScriptedPoint {
                    at,
                    x: x1,
                    y: y1,
                    what: app::PointerEdge::Press,
                });
                pointer.push(app::ScriptedPoint {
                    at: at + app::DRAG_STEP,
                    x: x2,
                    y: y2,
                    what: app::PointerEdge::Move,
                });
                pointer.push(app::ScriptedPoint {
                    at: at + 2.0 * app::DRAG_STEP,
                    x: x2,
                    y: y2,
                    what: app::PointerEdge::Release,
                });
            }
            "--screen" => {
                let name = value("--screen")?;
                open_screen = Some(match name.as_str() {
                    "menu" => app::StartScreen::Menu,
                    "help" => app::StartScreen::Help(0),
                    other => match other.strip_prefix("help").map(str::parse::<usize>) {
                        // "help2" is the second page, so that a screenshot can
                        // reach the pages past the first.
                        Some(Ok(n)) if n >= 1 => app::StartScreen::Help(n - 1),
                        _ => return Err("--screen must be menu, help, or help2/help3".into()),
                    },
                });
            }
            "--directory" => directories.push(value("--directory")?),
            "--zones" => open_zones = true,
            "--security" => {
                let word = value("--security")?;
                security = Some(SecurityMode::parse(&word, mechanisms).map_err(|_| {
                    format!(
                        "--security must be {}, not `{word}`",
                        oss_session::security::words(mechanisms)
                    )
                })?)
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    // Soonest last, so the game screen pops them off the end as the clock passes.
    send.sort_by(|a, b| b.0.total_cmp(&a.0));
    // Soonest first: the app walks this one forwards. A stable sort keeps a
    // tap's down ahead of its up when both land on the same instant.
    press.sort_by(|a, b| a.at.total_cmp(&b.at));
    pointer.sort_by(|a, b| a.at.total_cmp(&b.at));
    let bench = bench_size.map(|size| crate::bench::Bench { size, ..bench });
    if let Some(path) = replay {
        if sandbox || server.is_some() {
            return Err("--replay can't be combined with --sandbox or --server".into());
        }
        return Ok(Some(app::Options {
            mode: app::Mode::Replay(path),
            assets_dir,
            continuum_dir,
            scale,
            middle_scales,
            vsync,
            fullscreen,
            screenshot,
            screenshot_at,
            quit_at,
            autopilot,
            press: press.clone(),
            pointer: pointer.clone(),
            send: send.clone(),
            mute,
            blink_log,
            volume: 60,
            config,
            bindings: Default::default(),
            settings_path: None,
            open_settings,
            open_screen,
            macros: Vec::new(),
            palette: Default::default(),
            ui_scale: 0.0,
            directories: directories.clone(),
            security: security.clone().unwrap_or_default(),
            security_from_cli: security.is_some(),
            // Replaced by `options_with` with what was supplied.
            supplied: Default::default(),
            identity: true,
            open_zones,
            pad: Default::default(),
            lvz,
            player_name: None,
            login_file: None,
            saved: Default::default(),
            form_from_command_line: false,
            bench,
        }));
    }
    let mut form_from_command_line = false;
    let mode = match (sandbox, server) {
        (true, Some(_)) => return Err("use either --sandbox or --server, not both".into()),
        (true, None) => {
            let ship = ship.unwrap_or(0);
            if ship == oss_session::SPECTATOR {
                return Err("the sandbox needs a ship (1-8)".into());
            }
            app::Mode::Sandbox { map, ship }
        }
        // Built once, for both ways in. The start-up screen fills in who you are
        // and where you are going on top of this, so an option added here reaches
        // the zone whether or not that screen was used -- which is what went wrong
        // when the screen built its own and five options were dropped on the floor.
        (false, server) => {
            let opts = Box::new(ServerOptions {
                server: server.unwrap_or_default(),
                // Filled from the settings file if not given; checked in `apply_config`.
                name: name.unwrap_or_default(),
                password: password.clone().unwrap_or_default(),
                arena,
                ship: ship.unwrap_or(oss_session::SPECTATOR),
                freq,
                follow,
                attach,
                record,
                security: security.clone().unwrap_or_default(),
                known_servers: None,
                identities: None,
                machine_id_file: None,
                new_user,
            });
            // A zone named with no password goes by way of the start-up screen,
            // filled in, with the password saved for that name in the box when
            // there is one, and waits for Enter as any start does: nothing is
            // sent unasked. Straight in, it sent an empty password unasked: a
            // refusal at best, and a wrong try towards the zone's lock-out at
            // worst. An empty `--password ""` is refused above.
            if opts.server.is_empty() {
                app::Mode::Login(opts)
            } else if password.is_none() {
                form_from_command_line = true;
                app::Mode::Login(opts)
            } else {
                app::Mode::Zone(opts)
            }
        }
    };
    Ok(Some(app::Options {
        mode,
        assets_dir,
        continuum_dir,
        scale,
        middle_scales,
        vsync,
        fullscreen,
        screenshot,
        screenshot_at,
        quit_at,
        autopilot,
        press,
        pointer,
        send,
        mute,
        blink_log,
        volume: 60,
        config,
        bindings: Default::default(),
        settings_path: None,
        open_settings,
        open_screen,
        macros: Vec::new(),
        palette: Default::default(),
        ui_scale: 0.0,
        directories,
        security_from_cli: security.is_some(),
        security: security.unwrap_or_default(),
        // Replaced by `options_with` with what was supplied.
        supplied: Default::default(),
        identity: true,
        open_zones,
        pad: Default::default(),
        lvz,
        player_name: None,
        login_file: None,
        saved: Default::default(),
        form_from_command_line,
        bench,
    }))
}

/// Reads the settings file and fills in what the command line didn't set.
/// The `<seconds>:<key>` both `--press` and `--hold` start with.
/// A number of seconds for one of the `--bench` options: 0 to a day.
fn secs_value(flag: &str, v: &str) -> Result<f32, String> {
    v.parse::<f32>()
        .ok()
        .filter(|s| (0.0..=86_400.0).contains(s))
        .ok_or_else(|| format!("{flag} takes a number of seconds"))
}

fn scripted_key(flag: &str, arg: &str) -> Result<(f32, winit::keyboard::KeyCode), String> {
    let (at, name) = arg
        .split_once(':')
        .ok_or_else(|| format!("{flag} needs <seconds>:<key>, e.g. 3:Enter"))?;
    let at: f32 = at
        .trim()
        .parse()
        .map_err(|_| format!("{flag} needs <seconds>:<key>, e.g. 3:Enter"))?;
    let key = config::key_from_name(name.trim())
        .ok_or_else(|| format!("{flag}: no key called {}", name.trim()))?;
    Ok((at, key))
}

fn apply_config(opts: &mut app::Options) -> Result<(), String> {
    let path = match &opts.config {
        Some(p) => p.clone(),
        None => match config::default_dir() {
            Some(dir) => dir.join(config::FILE_NAME),
            None => {
                log::warn!("no settings folder found; using defaults");
                return finish_options(opts, config::Config::default());
            }
        },
    };
    opts.login_file = path.parent().map(|dir| dir.join(game::login::FILE_NAME));
    opts.settings_path = Some(path.clone());
    let (cfg, warnings) =
        config::Config::load(&path, opts.config.is_some(), &opts.supplied.mechanisms)?;
    for w in warnings {
        log::warn!("{}: {w}", path.display());
    }
    log::info!("settings: {}", path.display());
    finish_options(opts, cfg)
}

/// `name`, if it is one a zone can be sent: no longer than SubSpace 1.34's
/// name box allows, and nothing that box refuses. A longer one is refused
/// rather than cut, because the cut name would log in as a different account.
fn name_fits(name: String, what: &str) -> Result<String, String> {
    if name.chars().count() > oss_session::MAX_NAME {
        return Err(format!(
            "{what} is longer than {} characters",
            oss_session::MAX_NAME
        ));
    }
    if let Some(why) = oss_session::name_refusal(&name) {
        return Err(format!("{what}: {why}"));
    }
    Ok(name)
}

fn finish_options(opts: &mut app::Options, cfg: config::Config) -> Result<(), String> {
    // Kept as read, for the settings screen to start from: what follows lays
    // the command line over these values for this run only.
    opts.saved = cfg.clone();
    opts.scale = opts.scale.or(cfg.scale);
    opts.middle_scales = opts.middle_scales.or(Some(cfg.middle_scales));
    opts.vsync |= cfg.vsync;
    opts.fullscreen |= cfg.fullscreen;
    opts.mute |= cfg.mute;
    opts.blink_log |= cfg.blink_log;
    opts.volume = cfg.volume;
    opts.bindings = cfg.bindings;
    opts.macros = cfg.macros;
    opts.palette = cfg.palette;
    opts.ui_scale = cfg.ui_scale;
    opts.pad = cfg.pad;
    opts.directories.extend(cfg.directories);
    // The command line wins over the settings file. The file's word is read
    // against this build's mechanisms here, not when the file is parsed, so a
    // word this build does not know is reported and left in the file as it is:
    // `opts.saved` keeps it, and a Save writes it back untouched.
    if !opts.security_from_cli {
        opts.security = match SecurityMode::parse(&cfg.security, &opts.supplied.mechanisms) {
            Ok(mode) => mode,
            Err(e) => {
                log::warn!(
                    "settings: [network] security: {e}; using auto for this run, and \
                     leaving the setting as it is"
                );
                SecurityMode::Auto
            }
        };
    }
    opts.identity = cfg.identity;
    opts.player_name = cfg.name.clone();
    if let app::Mode::Zone(z) = &mut opts.mode
        && z.name.is_empty()
    {
        match cfg.name {
            Some(name) => z.name = name_fits(name, "the settings file's name")?,
            // No name anywhere: ask on the start-up screen, carrying everything
            // else the command line asked for rather than starting again from
            // nothing.
            None => opts.mode = app::Mode::Login(z.clone()),
        }
    }
    // The same for a zone named with no password, which goes by way of the
    // form: the settings file's name, as straight in, and with no name
    // anywhere the form asks for one and is not laid out as the command line's.
    if opts.form_from_command_line
        && let app::Mode::Login(z) = &mut opts.mode
        && z.name.is_empty()
    {
        match opts.player_name.clone() {
            Some(name) => z.name = name,
            None => opts.form_from_command_line = false,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Option<app::Options>, String> {
        parse_args(
            s.split_whitespace().map(String::from),
            &MechanismRegistry::builtin(),
        )
    }

    /// `--version` on its own is the version; among other options it is
    /// refused, rather than taken for the help or ignored. The help lists it.
    /// The blink log is off unless the command line or the settings file asks.
    #[test]
    fn the_blink_log_is_asked_for_by_the_flag_or_the_settings_file() {
        let mut o = parse("--sandbox").unwrap().unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert!(!o.blink_log, "off to begin with");
        let mut o = parse("--sandbox --blink-log").unwrap().unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert!(o.blink_log);
        let cfg = config::Config {
            blink_log: true,
            ..Default::default()
        };
        let mut o = parse("--sandbox").unwrap().unwrap();
        finish_options(&mut o, cfg).unwrap();
        assert!(o.blink_log);
    }

    #[test]
    fn version_is_asked_for_on_its_own() {
        let args = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(asks_for_version(&args("--version")));
        assert!(!asks_for_version(&args("")));
        assert!(!asks_for_version(&args("--help")));
        assert!(!asks_for_version(&args("--version --sandbox")));
        assert!(!asks_for_version(&args("--sandbox --version")));
        assert_eq!(
            version_line(),
            format!("oss-client {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            parse("--sandbox --version").err().as_deref(),
            Some("--version is given on its own")
        );
        assert!(usage(&MechanismRegistry::builtin()).contains("\n  --version "));
    }

    /// `--name` takes what SubSpace 1.34's name box takes, 23 characters, and
    /// refuses a longer name rather than cutting it into someone else's.
    #[test]
    fn a_name_longer_than_23_characters_is_refused() {
        let o = parse("--server x:1 --name Abcdefghijklmnopqrs1234 --password pw")
            .unwrap()
            .unwrap();
        assert!(
            matches!(&o.mode, app::Mode::Zone(z) if z.name == "Abcdefghijklmnopqrs1234"),
            "straight in, with the whole name"
        );
        let e = parse("--server x:1 --name Abcdefghijklmnopqrs12345 --password pw").err();
        assert_eq!(e.as_deref(), Some("--name is longer than 23 characters"));
        let e = parse("--server x:1 --name _ab --password pw").err();
        assert_eq!(
            e.as_deref(),
            Some("--name: Player name cannot start with a symbol.")
        );
    }

    /// `--password` takes what a login carries, 31 characters, and refuses a
    /// longer one rather than sending the zone only its start.
    #[test]
    fn a_password_longer_than_a_login_carries_is_refused() {
        let max = crate::game::login::MAX_PASSWORD;
        let fits = "p".repeat(max);
        let o = parse(&format!("--server x:1 --name Bob --password {fits}"))
            .unwrap()
            .unwrap();
        assert!(
            matches!(&o.mode, app::Mode::Zone(z) if z.password == fits),
            "straight in, with the whole password"
        );
        let long = "p".repeat(max + 1);
        let e = parse(&format!("--server x:1 --name Bob --password {long}")).err();
        assert_eq!(
            e.as_deref(),
            Some("--password is longer than 31 characters, the most a login can carry")
        );
        assert!(usage(&MechanismRegistry::builtin()).contains("At most 31 characters"));
    }

    /// A mechanism registered in one line is a word `--security` takes, and the
    /// help lists it with the built-ins; one this build does not have is refused
    /// with the words it does take.
    #[test]
    fn a_registered_mechanism_is_selectable_and_in_the_help() {
        use oss_session::security::{Era, SecurityMode};
        use oss_session::test_zone::dummy_mechanism;

        let mut supplied = Supplied::default();
        supplied
            .mechanisms
            .register(dummy_mechanism(
                "dummy@example.org",
                "Dummy",
                Era::Modern,
                2000,
            ))
            .unwrap();

        let o = parse_args(
            ["--security", "dummy@example.org", "--sandbox"]
                .into_iter()
                .map(String::from),
            &supplied.mechanisms,
        )
        .unwrap()
        .unwrap();
        assert_eq!(o.security.name(), "dummy@example.org");
        assert!(o.security_from_cli);

        let help = usage(&supplied.mechanisms);
        let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains(
                "--security <mode> auto (the default) tries the automatic order, \
                 OpenSecurity, then Dummy, then Subspace,"
            ),
            "{help}"
        );
        assert!(
            flat.contains("Or name one mechanism: none, vie, dummy@example.org or opensec."),
            "{help}"
        );
        assert!(!help.contains("{security}"));
        // The lines written for `--security` fit, each after the first indented
        // under the option's description.
        let security: Vec<&str> = help
            .lines()
            .skip_while(|l| !l.starts_with("  --security"))
            .take_while(|l| !l.starts_with("  --config"))
            .collect();
        assert!(security.len() > 1, "{help}");
        for line in &security {
            assert!(line.len() <= 80, "{line:?}");
        }
        for line in &security[1..] {
            assert!(line.starts_with(&" ".repeat(28)), "{line:?}");
        }

        // The built-in help says the built-ins, and nothing about the dummy.
        let plain = usage(&MechanismRegistry::builtin());
        assert!(!plain.contains("dummy"), "{plain}");
        assert!(plain.contains("auto (the default)"), "{plain}");

        // Without the registration the word is refused, with the list.
        let Err(err) = parse("--security dummy@example.org --sandbox") else {
            panic!("an unregistered mechanism is refused")
        };
        assert_eq!(
            err,
            "--security must be auto, none, vie or opensec, not `dummy@example.org`"
        );
        assert_eq!(
            parse("--security VIE --sandbox").unwrap().unwrap().security,
            SecurityMode::parse("vie", &MechanismRegistry::builtin()).unwrap()
        );
        assert_eq!(
            parse("--sandbox").unwrap().unwrap().security,
            SecurityMode::Auto
        );
    }

    /// The start-up screen is a way into a zone like any other, so what the command
    /// line asked for has to reach it. Every one of these was dropped on the floor
    /// by the version that built the screen its own options: a player who typed
    /// `--record` and then used the form got no recording and no complaint.
    #[test]
    fn the_start_up_screen_is_given_what_the_command_line_asked_for() {
        let o = parse("--record visit.ossr --freq 3 --follow Ace --attach Mate --new-user")
            .unwrap()
            .unwrap();
        let app::Mode::Login(z) = &o.mode else {
            panic!("no --server: the start-up screen")
        };
        assert_eq!(
            z.record.as_deref(),
            Some(PathBuf::from("visit.ossr").as_path())
        );
        assert_eq!(z.freq, Some(3));
        assert_eq!(z.follow.as_deref(), Some("Ace"));
        assert_eq!(z.attach.as_deref(), Some("Mate"));
        assert!(z.new_user);

        // And when a zone was named but no name was found anywhere, the screen is
        // asked for the name -- not for everything else over again.
        let mut o = parse("--server x:1 --record visit.ossr --freq 3")
            .unwrap()
            .unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        let app::Mode::Login(z) = &o.mode else {
            panic!("no name: ask for one")
        };
        assert_eq!(
            (z.server.as_str(), z.freq, z.record.is_some()),
            ("x:1", Some(3), true)
        );
    }

    /// `--press` exists so the start-up screen can be driven at all: `--server`
    /// goes straight round it and `--send` only types once you are in a game.
    #[test]
    fn scripted_key_presses_parse_and_sort() {
        use app::ScriptedEdge::{Down, Up};
        use winit::keyboard::KeyCode as K;
        let o = parse("--press 4:Enter --press 2:ArrowDown --press 3:Tab")
            .unwrap()
            .unwrap();
        let got: Vec<_> = o.press.iter().map(|k| (k.at, k.key, k.what)).collect();
        assert_eq!(
            got,
            vec![
                (2.0, K::ArrowDown, Down),
                (2.0, K::ArrowDown, Up),
                (3.0, K::Tab, Down),
                (3.0, K::Tab, Up),
                (4.0, K::Enter, Down),
                (4.0, K::Enter, Up),
            ],
            "soonest first, because the app walks the list forwards, and a tap's \
             down stays ahead of its up"
        );
        assert!(parse("--press Enter").is_err(), "no time");
        assert!(parse("--press soon:Enter").is_err(), "time is not a number");
        assert!(parse("--press 3:Nonesuch").is_err(), "no such key");
    }

    /// `--drag` is to `--click` what `--hold` is to `--press`. Something
    /// drag-sensed reads the pointer where it is while the button is down, so
    /// a press and a release at one instant -- a click -- moves it nowhere.
    #[test]
    fn a_scripted_drag_presses_moves_and_lets_go() {
        use app::PointerEdge::{Move, Press, Release};
        let o = parse("--click 1:10,20 --drag 2:408,286:460,286")
            .unwrap()
            .unwrap();
        let got: Vec<_> = o.pointer.iter().map(|p| (p.at, p.x, p.y, p.what)).collect();
        assert_eq!(
            got,
            vec![
                // A click is a tap: both edges at once, in the one place.
                (1.0, 10.0, 20.0, Press),
                (1.0, 10.0, 20.0, Release),
                // A drag takes hold where it started and lets go where it ended.
                (2.0, 408.0, 286.0, Press),
                (2.0 + app::DRAG_STEP, 460.0, 286.0, Move),
                (2.0 + 2.0 * app::DRAG_STEP, 460.0, 286.0, Release),
            ],
            "soonest first, and a press stays ahead of the release it belongs to"
        );
        assert!(parse("--drag 2:408,286").is_err(), "only one point");
        assert!(
            parse("--drag 2:408:460,286").is_err(),
            "a point without a y"
        );
        assert!(
            parse("--drag 2:408,286:460,286:9,9").is_err(),
            "three points"
        );
        assert!(
            parse("--drag soon:1,2:3,4").is_err(),
            "time is not a number"
        );
    }

    /// `--hold` is the other half: `--press` taps, so nothing that has to be held
    /// -- thrust, the afterburner, the guns -- could be scripted at all.
    #[test]
    fn a_held_key_goes_down_repeats_and_comes_up() {
        use app::ScriptedEdge::{Down, Repeat, Up};
        use winit::keyboard::KeyCode as K;
        let o = parse("--hold 3:ArrowUp:1").unwrap().unwrap();
        assert_eq!(o.press.first().map(|k| (k.at, k.key, k.what)), {
            Some((3.0, K::ArrowUp, Down))
        });
        assert_eq!(o.press.last().map(|k| (k.at, k.key, k.what)), {
            Some((4.0, K::ArrowUp, Up))
        });
        let repeats = o.press.iter().filter(|k| k.what == Repeat).count();
        // Half a second of delay, then thirty a second for the other half.
        assert_eq!(repeats, 15, "a held key repeats the way a keyboard does");
        assert!(
            o.press.iter().all(|k| (3.0..=4.0).contains(&k.at)),
            "every event falls inside the hold"
        );
        assert!(parse("--hold 3:ArrowUp").is_err(), "no duration");
        assert!(parse("--hold 3:ArrowUp:0").is_err(), "a hold of nothing");
        assert!(parse("--hold 3:Nonesuch:1").is_err(), "no such key");
    }

    /// The middle-scale look: the flag wins for the run, the settings file's
    /// word stands without it, and sharp is what neither saying gives.
    #[test]
    fn middle_scales_come_from_the_flag_then_the_file() {
        use config::MiddleScales::{Nearest, Sharp};
        let mut o = parse("--sandbox --middle-scales nearest").unwrap().unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert_eq!(o.middle_scales, Some(Nearest), "the flag");
        let file = config::Config {
            middle_scales: Nearest,
            ..Default::default()
        };
        let mut o = parse("--sandbox").unwrap().unwrap();
        finish_options(&mut o, file.clone()).unwrap();
        assert_eq!(o.middle_scales, Some(Nearest), "the file");
        let mut o = parse("--sandbox --middle-scales sharp").unwrap().unwrap();
        finish_options(&mut o, file).unwrap();
        assert_eq!(o.middle_scales, Some(Sharp), "the flag over the file");
        let mut o = parse("--sandbox").unwrap().unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert_eq!(o.middle_scales, Some(Sharp), "neither");
        assert!(parse("--sandbox --middle-scales blurry").is_err());
    }

    #[test]
    fn parses_sandbox_and_server() {
        let o = parse("--sandbox m.lvl --ship 3 --scale 2 --vsync")
            .unwrap()
            .unwrap();
        assert!(matches!(
            &o.mode,
            app::Mode::Sandbox { map: Some(map), ship: 2 } if map == &PathBuf::from("m.lvl")
        ));
        assert_eq!((o.scale, o.vsync), (Some(2.0), true));
        let o = parse("--sandbox --scale 1.5").unwrap().unwrap();
        assert_eq!(o.scale, Some(1.5), "a middle scale");
        assert!(parse("--sandbox --scale 0.5").is_err());
        let o = parse("--sandbox --ship 2").unwrap().unwrap();
        assert!(matches!(&o.mode, app::Mode::Sandbox { map: None, ship: 1 }));
        let o = parse("--server 127.0.0.1:5000 --name Bob --ship 4 --password pw")
            .unwrap()
            .unwrap();
        assert!(matches!(&o.mode, app::Mode::Zone(z) if z.name == "Bob" && z.ship == 3));
        assert!(!o.form_from_command_line);
        let mut o = parse("--server x:1").unwrap().unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert!(
            matches!(&o.mode, app::Mode::Login(z) if z.server == "x:1"),
            "no name: ask for one"
        );
        let cfg = config::Config {
            name: Some("Ace".into()),
            scale: Some(3.0),
            vsync: true,
            ..Default::default()
        };
        let mut o = parse("--server x:1 --scale 2 --password pw")
            .unwrap()
            .unwrap();
        finish_options(&mut o, cfg).unwrap();
        assert!(matches!(&o.mode, app::Mode::Zone(z) if z.name == "Ace"));
        assert_eq!((o.scale, o.vsync), (Some(2.0), true), "flags win");
        assert!(parse("--ship 9 --sandbox m.lvl").is_err());
        assert!(parse("--sandbox m.lvl --ship spec").is_err());
        assert!(matches!(
            parse("").unwrap().unwrap().mode,
            app::Mode::Login(z) if z.server.is_empty()
        ));
        assert!(parse("--help").unwrap().is_none());
    }

    /// A zone named with no password went straight in and sent an empty one,
    /// unasked: a refusal, and a wrong try towards the zone's lock-out. Now it
    /// goes by way of the start-up screen, filled in, which waits for Enter.
    /// `--password ""` is refused: a zone that checks no password is given a
    /// throwaway one, such as `x`.
    #[test]
    fn a_zone_with_no_password_goes_by_way_of_the_form() {
        let mut o = parse("--server x:1 --name Bob --ship 2").unwrap().unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert!(
            matches!(&o.mode, app::Mode::Login(z) if z.server == "x:1" && z.name == "Bob" && z.ship == 1),
            "the form, filled in with what the command line named"
        );
        assert!(
            o.form_from_command_line,
            "laid out as the command line asked"
        );

        let mut o = parse("--server x:1 --name Bob --password pw")
            .unwrap()
            .unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert!(matches!(&o.mode, app::Mode::Zone(z) if z.password == "pw"));
        assert!(!o.form_from_command_line);

        let refused = parse_args(
            ["--server", "x:1", "--name", "Bob", "--password", ""]
                .into_iter()
                .map(String::from),
            &MechanismRegistry::builtin(),
        );
        assert!(refused.is_err(), "an empty password is refused, never sent");

        let o = parse("").unwrap().unwrap();
        assert!(
            !o.form_from_command_line,
            "no zone named: the form, as ever"
        );

        // No --name: the settings file's, as straight in; with none there
        // either, the form asks for one.
        let cfg = config::Config {
            name: Some("Ace".into()),
            ..Default::default()
        };
        let mut o = parse("--server x:1").unwrap().unwrap();
        finish_options(&mut o, cfg).unwrap();
        assert!(matches!(&o.mode, app::Mode::Login(z) if z.name == "Ace"));
        assert!(o.form_from_command_line);
        let mut o = parse("--server x:1").unwrap().unwrap();
        finish_options(&mut o, config::Config::default()).unwrap();
        assert!(!o.form_from_command_line, "no name anywhere: ask for one");
    }
}
