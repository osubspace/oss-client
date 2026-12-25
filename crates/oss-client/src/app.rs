//! Window/event loop glue: owns the window, renderer, input devices and the current
//! screen (connecting to a zone, or in the game).

use std::path::PathBuf;
use std::sync::Arc;

use oss_assets::{AssetDirs, AssetSearch};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::audio::Audio;
use crate::game::account::{Answer, Prompt};
use crate::game::art::{self, Art};
use crate::game::input::{InputState, Stroke, char_for, shifted_char};
use crate::game::login::{Choice, Login};
use crate::game::online::{LoginEnd, Online, ServerOptions, Supplied};
use crate::game::remember;
use crate::game::sandbox::Sandbox;
use crate::game::settings_ui::{SettingsUi, UiAction};
use crate::game::start_spots::{Rect, Spot, Spots};
use crate::game::view::{Canvas, color, ui_color};
use crate::gfx::{FrameError, Renderer, TextureId};

/// An in-game screen `--screen` can put up at start, so that a screenshot can
/// catch one without a key being pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartScreen {
    Menu,
    /// A help page, counted from zero.
    Help(usize),
}

/// What to play.
pub enum Mode {
    /// Offline, on a local map (or the built-in one).
    Sandbox { map: Option<PathBuf>, ship: u8 },
    /// Online, in a zone.
    Zone(Box<ServerOptions>),
    /// The start-up screen, carrying everything the command line asked for so that
    /// going in through the form reaches the zone with the same options as going in
    /// straight from the command line.
    Login(Box<ServerOptions>),
    /// Playing a replay file back.
    Replay(PathBuf),
}

/// One scheduled keyboard event in a scripted run.
///
/// `--press` is a tap: the key goes down and comes up in the same frame, which
/// is all an edge-triggered screen looks at. `--hold` keeps it down, and repeats
/// it the way a real keyboard does, because a harness that holds a key without
/// repeating it is not holding a key.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptedKey {
    /// Seconds after the window opened.
    pub at: f32,
    pub key: winit::keyboard::KeyCode,
    pub what: ScriptedEdge,
}

/// What a [`ScriptedKey`] does to the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptedEdge {
    Down,
    /// The OS repeating a key that is being held.
    Repeat,
    Up,
}

/// A held key does nothing for half a second, then about thirty a second.
///
/// Windows' own defaults, and the rate itself matters to nothing: what reads
/// repeats only asks whether one arrived. Expanded at parse time so the frame
/// loop stays a walk down one sorted list.
pub const REPEAT_DELAY: f32 = 0.5;
/// Repeats a second once they start. See [`REPEAT_DELAY`].
pub const REPEAT_RATE: u32 = 30;

/// One scripted pointer event, in UI pixels.
///
/// `--click` is a press and a release at the same instant, which is all a
/// click-sensed thing looks at. `--drag` puts a move between them and spreads
/// the three over separate frames, so a press in one place leaves the pointer
/// in another. Nothing the client draws is dragged today; the flag stays so
/// that a screen that grows something to drag can be tested without one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptedPoint {
    /// Seconds after the window opened.
    pub at: f32,
    pub x: f32,
    pub y: f32,
    pub what: PointerEdge,
}

/// What a [`ScriptedPoint`] does to the pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerEdge {
    Press,
    /// The pointer moving with the button down, which is what makes a drag one.
    Move,
    Release,
}

/// How far apart a scripted drag's press, move and release are put.
///
/// Anything over one frame will do; this is a handful of them, so a drag still
/// reads as one gesture where a run is being watched. Expanded at parse time so
/// the frame loop stays a walk down one sorted list.
pub const DRAG_STEP: f32 = 0.05;

/// How many lines of the settings window's lists one notch of the wheel moves.
const WHEEL_LINES: i32 = 3;

/// The events `--hold <at>:<key>:<secs>` arrives as: down, then repeats, then up.
///
/// The repeats are counted rather than stepped up to, so how many there are does
/// not turn on where a float lands.
pub fn hold_events(at: f32, key: winit::keyboard::KeyCode, secs: f32) -> Vec<ScriptedKey> {
    let mut v = vec![ScriptedKey {
        at,
        key,
        what: ScriptedEdge::Down,
    }];
    let repeats = ((secs - REPEAT_DELAY).max(0.0) * REPEAT_RATE as f32) as u32;
    for n in 0..repeats {
        v.push(ScriptedKey {
            at: at + REPEAT_DELAY + n as f32 / REPEAT_RATE as f32,
            key,
            what: ScriptedEdge::Repeat,
        });
    }
    v.push(ScriptedKey {
        at: at + secs,
        key,
        what: ScriptedEdge::Up,
    });
    v
}

pub struct Options {
    pub mode: Mode,
    /// Asset folder overriding the bundled assets (`--assets-dir`).
    pub assets_dir: Option<PathBuf>,
    /// A Continuum install to take assets from (`--continuum-dir`).
    pub continuum_dir: Option<PathBuf>,
    /// Pixel scale, a quarter from 1 to 8; `None` takes it from the display.
    pub scale: Option<f32>,
    /// How the middle scales draw: `--middle-scales`, else the settings file's.
    pub middle_scales: Option<crate::config::MiddleScales>,
    pub vsync: bool,
    pub fullscreen: bool,
    /// Save a frame to this file after a short warm-up, then exit.
    pub screenshot: Option<PathBuf>,
    /// Seconds after start to take the screenshot.
    pub screenshot_at: f32,
    /// `--quit-at`: leave after this many seconds, so a timed measurement run
    /// ends by itself and the frame-time summary is printed.
    pub quit_at: Option<f32>,
    /// Drive the ship automatically (for screenshots and smoke tests).
    pub autopilot: bool,
    /// `--press` and `--hold`: scripted keyboard events, soonest first (testing).
    ///
    /// The start-up screen is the one screen no scripted run could reach past,
    /// because `--server` goes straight round it and `--send` only types in game.
    /// This presses its keys, so the path from the form to an arena can be driven
    /// and photographed rather than described.
    ///
    /// The settings window reads the same input, so these drive it too: its
    /// sections, its lines, a rebind and a save can all be pressed.
    pub press: Vec<ScriptedKey>,
    /// `--click` and `--drag`, expanded into pointer edges at the given times
    /// and places, soonest first (testing).
    ///
    /// The start-up screen is mouse-driven, so without this nothing could check
    /// that it is -- the same hole `--press` was, one screen along. Positions
    /// are in UI pixels (game pixels from the top-left), which is what every
    /// position in the drawing code is in, so a click can be aimed at what a
    /// screenshot shows. The settings window is drawn in the same units, so a
    /// click on it is aimed the same way.
    pub pointer: Vec<ScriptedPoint>,
    /// `--send`: lines to type in game at the given times, for scripted smoke tests
    /// (a live `?go`, say). Sorted soonest-last, so the game screen pops them off the
    /// end as its clock passes them.
    pub send: Vec<(f32, String)>,
    pub mute: bool,
    /// `--blink-log`, or `[debug] blink_log`: keep the blink log (see
    /// `game::blink_log`).
    pub blink_log: bool,
    /// Master volume 0-100.
    pub volume: u32,
    /// `--config`: the settings file, if not the default one. It has to exist
    /// already; only the default one is written when it is missing.
    pub config: Option<PathBuf>,
    pub bindings: crate::game::input::Bindings,
    /// Where the settings file lives (for the settings window's Save).
    pub settings_path: Option<PathBuf>,
    /// `--settings`: open the settings window at start.
    pub open_settings: bool,
    /// An in-game screen to open as soon as the game starts (testing).
    pub open_screen: Option<StartScreen>,
    /// Macro keys from the settings file.
    pub macros: Vec<(crate::game::input::Binding, String)>,
    /// Directory servers for the zone browser.
    pub directories: Vec<String>,
    /// Connection encryption: the automatic order, or one mechanism by name.
    pub security: oss_session::security::SecurityMode,
    /// The mechanisms the client can speak, and the client the session presents
    /// itself as. The default is this repository's own: the built-in mechanisms,
    /// and [`oss_session::VieClient`].
    ///
    /// A build outside this repository registers its mechanisms in a
    /// [`Supplied`] and hands it to [`crate::options_with`], so that
    /// `--security` and the settings file know them; see the crate
    /// documentation.
    pub supplied: Supplied,
    /// `--security` was given (it wins over the settings file).
    pub security_from_cli: bool,
    /// Offer zones an OpenSec identity key.
    pub identity: bool,
    /// `--zones`: start on the zone browser.
    pub open_zones: bool,
    /// Accessibility settings.
    pub palette: crate::game::palette::PaletteKind,
    pub ui_scale: f32,
    /// Gamepad buttons per action.
    pub pad: crate::game::input::PadBindings,
    /// `--lvz`: LVZ files to show in the sandbox.
    pub lvz: Vec<PathBuf>,
    /// Player name from the settings file (the login screen's default).
    pub player_name: Option<String>,
    /// Where the login screen remembers the last zone and name.
    pub login_file: Option<PathBuf>,
    /// The settings file as it was read, before anything on the command line
    /// was laid over it.
    ///
    /// The settings screen starts from this, so its Save writes back what the
    /// file said plus what the player changed on the screen -- never what the
    /// command line asked for this once. It started from the merged options
    /// instead, and a test run's `--directory 127.0.0.1:4991` was saved into
    /// a real settings folder, twice over, leaving the next ordinary start
    /// with a local directory and no zone list.
    pub saved: crate::config::Config,
    /// `--server` with no `--password`: the start-up screen opens filled in as
    /// the command line asked, with the password saved for that name in the
    /// box when there is one, and waits for Enter or Play like any start.
    /// Nothing is sent before a key is pressed.
    pub form_from_command_line: bool,
    /// `--bench`: time the game's frames with no window, then exit.
    pub bench: Option<crate::bench::Bench>,
}

/// Waiting for the zone: shows progress until the arena is ready.
struct Connecting {
    net: Online,
    art: Art,
    atlas: TextureId,
    /// The form to go back to if the connection fails.
    login: Option<Login>,
    /// A question the zone has asked, drawn over the progress lines while it
    /// waits for an answer.
    prompt: Option<Prompt>,
    /// Enter held back for a moment after the question appears.
    guard: EnterGuard,
}

struct LoginScreen {
    login: Login,
    art: Art,
    atlas: TextureId,
    /// The zone list, which is part of this screen rather than a screen of its own.
    browser: crate::game::zones::ZoneBrowser,
    /// Where everything was drawn last frame, so the pointer can find it.
    /// Filled by [`draw_start_screen`] as it draws; see
    /// [`crate::game::start_spots`].
    spots: Spots,
    /// Fills in a saved password when the name has one and a zone is picked.
    recall: crate::game::remember::Recall,
    /// A Play waiting for the store to look up the saved password.
    hold: Option<crate::game::remember::Hold>,
    /// The zone rows as the last frame drew them: each row's index in the
    /// list then, and its zone's address. A click finds its zone here, not by
    /// the row's index in the list now, which pings may have re-sorted since.
    drawn_zones: Vec<(usize, String)>,
    /// Enter held back for a moment after the form appears.
    guard: EnterGuard,
}

enum Screen {
    Login(Box<LoginScreen>),
    Connecting(Box<Connecting>),
    Game(Box<Sandbox>),
    /// Placeholder while switching screens.
    Empty,
}

struct Running {
    window: Arc<Window>,
    renderer: Renderer,
    screen: Screen,
    scale: f32,
    started: std::time::Instant,
    captured: bool,
    /// The window can't be seen (minimised/covered); Windows then stops sending
    /// redraws, so the game is driven from `about_to_wait` without drawing.
    occluded: bool,
    /// The login form to come back to when the player leaves the game, as it was
    /// when they went in. `None` when the run never passed through it.
    front_end: Option<Login>,
}

struct App {
    options: Options,
    dir: AssetDirs,
    level: Vec<u8>,
    running: Option<Running>,
    input: InputState,
    gilrs: Option<gilrs::Gilrs>,
    /// The settings window, while it is open over whichever screen opened it.
    settings: Option<SettingsUi>,
    error: Option<String>,
    /// How far through [`Options::press`] the clock has got.
    pressed: usize,
    /// How far through [`Options::pointer`] the clock has got.
    pointed: usize,
    /// Where the pointer is, in UI pixels, while it is over the window.
    cursor: Option<(f32, f32)>,
    /// A left click arrived and the screen has not answered it yet. Held here
    /// rather than acted on in the event, so a click is read against the same
    /// regions, in the same place in the frame, as a key is.
    clicked: bool,
    /// This machine's password store, if it has one, for "Remember password".
    vault: crate::game::remember::Vault,
    /// The zone list as it stood when the player last pressed Play, as
    /// (address, name): where the window title finds a zone's name, for the
    /// zone played and for any zone a redirect sends the connection on to.
    zone_names: Vec<(String, String)>,
    /// The zone address the window title names now, so the title changes only
    /// when the connection moves to another zone.
    titled: Option<String>,
    /// The modifier keys as the window last reported them. It reports them on
    /// gaining focus too, and leaves out the Ctrl that Windows makes up for
    /// AltGr, so this is what the login form's shortcut rule trusts.
    modifiers: winit::keyboard::ModifiersState,
}

/// The window's title while connected: the zone's name from the zone list when
/// its address is listed there, then the address.
///
/// An address typed by hand or given with `--server` has no name unless it is
/// one the list holds, and after a redirect the new address is looked up afresh:
/// the name of the zone that did the redirecting is never carried over to
/// another address.
fn window_title(server: &str, names: &[(String, String)]) -> String {
    match names
        .iter()
        .find(|(address, name)| address == server && !name.trim().is_empty())
    {
        Some((_, name)) => format!("Open SubSpace — {} — {server}", name.trim()),
        None => format!("Open SubSpace — {server}"),
    }
}

pub fn run(options: Options) -> Result<(), String> {
    let search = AssetSearch {
        assets_dir: options.assets_dir.clone(),
        continuum_dir: options.continuum_dir.clone(),
        // A binary built from the checkout also finds the repository's bundled
        // folder, in every profile. This used to be gated on `debug_assertions`,
        // which made `cargo run --release -p oss-client` -- the command the README
        // gives first -- fail on any machine without a Continuum install, because
        // nothing copies `assets/classic` next to the executable. It is still
        // ordered after the folder beside the executable, so a packaged build that
        // ships its own assets wins.
        //
        // The folder is found at run time, by walking up from the running
        // executable. It used to be `env!("CARGO_MANIFEST_DIR")`, which resolves
        // when the client is compiled and therefore wrote the building machine's
        // absolute path -- its user name included -- into every binary built from
        // it, shipped ones included. An installed copy finds nothing above itself
        // and the search simply moves on, as it did with a baked path that did not
        // exist on the player's machine.
        dev_dir: oss_assets::checkout_assets_dir(),
        discover_install: true,
    };
    let dir = AssetDirs::locate(&search).map_err(|e| {
        format!(
            "{e}
Put the game graphics in assets/classic beside the program, or point --assets-dir ({}) or --continuum-dir at a folder that has them.",
            oss_assets::ASSETS_ENV_VAR
        )
    })?;
    let shown: Vec<String> = dir
        .roots()
        .iter()
        .map(|r| r.display().to_string())
        .collect();
    log::info!("assets: {}", shown.join(", "));
    for line in startup_lines(&options) {
        log::info!("{line}");
    }
    let level = match &options.mode {
        Mode::Sandbox { map: Some(map), .. } => {
            oss_assets::locate::read_file(map).map_err(|e| e.to_string())?
        }
        Mode::Sandbox { map: None, .. } => crate::game::default_map::default_map(),
        Mode::Zone(_) | Mode::Login(_) | Mode::Replay(_) => Vec::new(),
    };
    if let Some(bench) = &options.bench {
        return crate::bench::run(&options, bench, &dir, &level);
    }

    let event_loop = EventLoop::new().map_err(|e| e.to_string())?;
    event_loop.set_control_flow(ControlFlow::Poll);
    let gilrs = match gilrs::Gilrs::new() {
        Ok(g) => Some(g),
        Err(e) => {
            log::warn!("gamepads unavailable: {e}");
            None
        }
    };
    let mut input = InputState::new(options.bindings.clone());
    input.set_pad_bindings(options.pad.clone());
    let mut app = App {
        options,
        dir,
        level,
        running: None,
        input,
        gilrs,
        settings: None,
        error: None,
        pressed: 0,
        pointed: 0,
        clicked: false,
        cursor: None,
        vault: crate::game::remember::Vault::probe(),
        zone_names: Vec::new(),
        titled: None,
        modifiers: winit::keyboard::ModifiersState::empty(),
    };
    event_loop.run_app(&mut app).map_err(|e| e.to_string())?;
    // A delete asked for in the last frame, say, is not lost with the program:
    // a store still being asked for has the same two seconds to answer, and a
    // delete still waiting for it on a form is handed over then.
    app.vault.wait(std::time::Duration::from_secs(2));
    for login in App::forms(&mut app.running) {
        hand_deletes_to_the_store(login, None, &app.vault);
    }
    remember::finish_pending(std::time::Duration::from_secs(2));
    match app.error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Leaves the zone before the process ends.
///
/// `event_loop.exit()` only stops the loop, and nothing in the transport sends a
/// disconnect on drop, so every quit -- the Esc menu, the window close button, a
/// finished `--screenshot` run -- reached the server as a timeout and left it
/// holding the slot. Called on each exit that might have a live session.
fn leave_zone(screen: &mut Screen) {
    match screen {
        Screen::Game(game) => game.disconnect(),
        Screen::Connecting(conn) => conn.net.disconnect(),
        _ => {}
    }
}

impl App {
    fn fail(&mut self, event_loop: &ActiveEventLoop, msg: String) {
        log::error!("{msg}");
        self.error = Some(msg);
        event_loop.exit();
    }

    /// Every login form the run holds: on screen, behind the connecting
    /// screen, or kept for the way back from the game.
    fn forms(running: &mut Option<Running>) -> Vec<&mut Login> {
        let Some(run) = running.as_mut() else {
            return Vec::new();
        };
        let mut forms = Vec::new();
        match &mut run.screen {
            Screen::Login(ls) => forms.push(&mut ls.login),
            Screen::Connecting(conn) => forms.extend(conn.login.as_mut()),
            _ => {}
        }
        forms.extend(run.front_end.as_mut());
        forms
    }

    /// Leaves the game for the front end, which is where SubSpace and Continuum
    /// put you when you pick Quit on the menu: the program only ends when you quit
    /// the front end itself.
    ///
    /// The form comes back as it was on the way in. A run that started straight in
    /// a zone (`--server`) or in the sandbox never saw one, so one is made from the
    /// settings and from what that run was playing -- the originals always have a
    /// front end to come back to, and vanishing is the thing being fixed.
    fn back_to_front_end(&mut self, ended: LoginEnd) -> Result<(), String> {
        let Some(run) = self.running.as_mut() else {
            return Ok(());
        };
        let mut login = run
            .front_end
            .take()
            .unwrap_or_else(|| form_for_run(&self.options));
        login.error = None;
        let recall = back_on_the_form(&mut login, ended, &self.vault);
        let (art, atlas) = load_art(&self.dir, &mut run.renderer)?;
        run.screen = Screen::Login(Box::new(LoginScreen {
            login,
            art,
            atlas,
            browser: crate::game::zones::ZoneBrowser::open(&self.options.directories),
            spots: Spots::default(),
            recall,
            hold: None,
            drawn_zones: Vec::new(),
            guard: EnterGuard::new(std::time::Instant::now(), enter_held(&self.input)),
        }));
        run.window.set_title("Open SubSpace");
        self.titled = None;
        self.settings = None;
        self.input.clear();
        run.window.request_redraw();
        Ok(())
    }

    fn audio(&self) -> Option<Audio> {
        if self.options.mute {
            None
        } else {
            Audio::new(&self.dir, self.options.volume)
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.running.is_some() {
            return;
        }
        let title = match &self.options.mode {
            Mode::Sandbox { .. } => "Open SubSpace — sandbox".to_string(),
            Mode::Zone(z) => window_title(&z.server, &[]),
            Mode::Login(_) => "Open SubSpace".to_string(),
            Mode::Replay(p) => format!("Open SubSpace — replay {}", p.display()),
        };
        let mut attrs = Window::default_attributes()
            .with_title(title)
            .with_inner_size(LogicalSize::new(1280.0, 800.0));
        if self.options.fullscreen {
            attrs = attrs.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => return self.fail(event_loop, format!("window: {e}")),
        };
        let mut renderer = match Renderer::new(window.clone(), self.options.vsync) {
            Ok(r) => r,
            Err(e) => return self.fail(event_loop, format!("graphics: {e}")),
        };
        renderer.set_middle_scales(self.options.middle_scales.unwrap_or_default());
        let scale = wanted_scale(self.options.scale, window.scale_factor());
        let screen = match &self.options.mode {
            Mode::Sandbox { ship, .. } => {
                match Sandbox::new(
                    &mut renderer,
                    &self.dir,
                    &self.level,
                    *ship,
                    scale,
                    self.audio(),
                ) {
                    Ok(mut s) => {
                        s.aim_bot = self.options.autopilot;
                        s.scripted = self.options.send.clone();
                        s.open_settings = self.options.open_settings;
                        s.open_screen(self.options.open_screen);
                        for path in &self.options.lvz {
                            match oss_assets::locate::read_file(path) {
                                Ok(data) => s.load_lvz(&path.display().to_string(), &data),
                                Err(e) => log::warn!("{e}"),
                            }
                        }
                        s.macros = self.options.macros.clone();
                        s.blink = blink_log(&self.options);
                        s.palette = self.options.palette;
                        s.ui_scale_extra = self.options.ui_scale;
                        Screen::Game(Box::new(s))
                    }
                    Err(e) => return self.fail(event_loop, e),
                }
            }
            Mode::Zone(z) => {
                let mut z = (**z).clone();
                apply_settings(&self.options, &mut z);
                let z = &z;
                let size = window.inner_size();
                let res = view_size(size.width, size.height, scale);
                let net = match Online::connect(z, res, &self.options.supplied) {
                    Ok(n) => n,
                    Err(e) => return self.fail(event_loop, e),
                };
                let (art, atlas) = match load_art(&self.dir, &mut renderer) {
                    Ok(a) => a,
                    Err(e) => return self.fail(event_loop, e),
                };
                Screen::Connecting(Box::new(Connecting {
                    net,
                    art,
                    atlas,
                    login: None,
                    prompt: None,
                    guard: EnterGuard::default(),
                }))
            }
            Mode::Replay(path) => {
                let net = match Online::open_replay(path) {
                    Ok(n) => n,
                    Err(e) => return self.fail(event_loop, e),
                };
                let (art, atlas) = match load_art(&self.dir, &mut renderer) {
                    Ok(a) => a,
                    Err(e) => return self.fail(event_loop, e),
                };
                Screen::Connecting(Box::new(Connecting {
                    net,
                    art,
                    atlas,
                    login: None,
                    prompt: None,
                    guard: EnterGuard::default(),
                }))
            }
            Mode::Login(z) => {
                let (art, atlas) = match load_art(&self.dir, &mut renderer) {
                    Ok(a) => a,
                    Err(e) => return self.fail(event_loop, e),
                };
                let mut login = Login::load(
                    self.options.login_file.as_deref(),
                    self.options.player_name.as_deref(),
                    z.clone(),
                );
                if self.options.open_zones {
                    login.focus_zones();
                }
                // A zone named on the command line with no password: the form
                // carries what the command line sent, as straight in, and
                // nothing left over from the last time the form was used. The
                // store fills the box as on any start, and nothing goes until
                // the player presses Enter or clicks Play.
                if self.options.form_from_command_line {
                    login.as_command_line(z);
                }
                Screen::Login(Box::new(LoginScreen {
                    login,
                    art,
                    atlas,
                    browser: crate::game::zones::ZoneBrowser::open(&self.options.directories),
                    spots: Spots::default(),
                    recall: Default::default(),
                    hold: None,
                    drawn_zones: Vec::new(),
                    guard: EnterGuard::new(std::time::Instant::now(), enter_held(&self.input)),
                }))
            }
        };
        window.request_redraw();
        self.running = Some(Running {
            window,
            renderer,
            screen,
            front_end: None,
            scale,
            started: std::time::Instant::now(),
            captured: false,
            occluded: false,
        });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if self.running.is_none() {
            return;
        }
        note_modifiers(&mut self.modifiers, &event);
        match event {
            WindowEvent::CloseRequested => {
                if let Some(run) = self.running.as_mut() {
                    leave_zone(&mut run.screen);
                }
                event_loop.exit()
            }
            WindowEvent::Resized(size) => {
                log::debug!("resized to {}x{}", size.width, size.height);
                if let Some(run) = self.running.as_mut() {
                    run.renderer.resize(size.width, size.height);
                }
            }
            WindowEvent::Focused(false) => self.input.clear(),
            WindowEvent::Focused(true) => {
                if let Some(Running {
                    screen: Screen::Game(game),
                    ..
                }) = self.running.as_mut()
                {
                    game.refocused();
                }
            }
            WindowEvent::Occluded(hidden) => {
                if let Some(run) = self.running.as_mut() {
                    run.occluded = hidden;
                    if !hidden {
                        run.window.request_redraw();
                    }
                }
            }
            // Every key goes into the client's own input, the settings window's
            // included: it reads the keystrokes from there in `frame`, which is
            // what lets a scripted `--press` reach it as it reaches every other
            // screen.
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                let code = match event.physical_key {
                    PhysicalKey::Code(code) => Some(code),
                    _ => None,
                };
                let on_a_form = self
                    .running
                    .as_ref()
                    .is_some_and(|r| matches!(r.screen, Screen::Login(_) | Screen::Connecting(_)));
                let text = typed_text(
                    event.text.as_deref().unwrap_or(""),
                    self.modifiers,
                    on_a_form,
                );
                self.input.window_key(
                    code,
                    text,
                    event.state == ElementState::Pressed,
                    event.repeat,
                    is_synthetic,
                );
            }
            // The pointer, which the start-up screen is built around: Continuum's
            // own is a set of named hot spots, so a keyboard-only version of it
            // is a gap rather than a shortfall. Kept to that screen for now --
            // the game underneath has no pointer of its own yet.
            WindowEvent::CursorMoved { position, .. } => {
                let Some(run) = self.running.as_mut() else {
                    return;
                };
                let scale = f64::from(run.scale.max(1.0));
                let at = ((position.x / scale) as f32, (position.y / scale) as f32);
                self.cursor = Some(at);
                if matches!(run.screen, Screen::Login(_)) || self.settings.is_some() {
                    run.window.request_redraw();
                }
            }
            WindowEvent::CursorLeft { .. } => self.cursor = None,
            // A click is held for `frame`, which hands it to the settings window
            // when that is open and to the screen underneath when it is not.
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => self.clicked = true,
            WindowEvent::MouseWheel { delta, .. } => {
                // `zoneup`/`zonedown` in the skin format are buttons beside the
                // list. The wheel over the list is where a pointer looks for
                // them now.
                let lines = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, y) => y,
                    winit::event::MouseScrollDelta::PixelDelta(p) => (p.y / 20.0) as f32,
                };
                // Not `signum`, which calls zero positive and would scroll on a
                // wheel that has not turned.
                let rows = if lines > 0.0 {
                    -1
                } else if lines < 0.0 {
                    1
                } else {
                    0
                };
                // The settings window's long lists (a line for every action)
                // scroll under the wheel wherever the pointer is.
                if let Some(ui) = self.settings.as_mut() {
                    ui.scroll(rows * WHEEL_LINES);
                    return;
                }
                let Some(run) = self.running.as_mut() else {
                    return;
                };
                let cursor = self.cursor;
                if let Screen::Login(ls) = &mut run.screen
                    && let Some((mx, my)) = cursor
                    && ls.spots.over_list(mx, my)
                {
                    ls.browser.scroll_by(rows);
                    ls.login.focus_zones();
                    if let Some(z) = ls.browser.zones.get(ls.browser.selected) {
                        ls.login.server.clone_from(&z.address);
                        ls.login.error = None;
                    }
                    run.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.frame(event_loop, true),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(run) = self.running.as_ref() else {
            return;
        };
        if run.occluded {
            // Keep the simulation and connection alive, at a modest rate.
            self.frame(event_loop, false);
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                std::time::Instant::now() + std::time::Duration::from_millis(5),
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Poll);
        }
    }
}

impl App {
    /// One frame: input, network, simulation and (when `draw`) rendering.
    fn frame(&mut self, event_loop: &ActiveEventLoop, draw: bool) {
        let frame_at = std::time::Instant::now();
        if let Some(g) = self.gilrs.as_mut() {
            while let Some(ev) = g.next_event() {
                let pressed = self.input.gamepad(ev.event);
                if let (Some(b), Some(ui)) = (pressed, self.settings.as_mut()) {
                    ui.capture_pad(b);
                }
            }
        }
        let audio_wanted = !self.options.mute;
        let Some(since_start) = self.running.as_ref().map(|r| r.started.elapsed()) else {
            return;
        };
        let elapsed = since_start.as_secs_f32();
        // Scripted pointer events: put the pointer there, then press, which is
        // the order a real pointer does it in and the order the hover highlight
        // needs. Every screen, the settings window included, keeps the same
        // pointer in the same units, which has a place and a click and nothing
        // else yet: a release is theirs to ignore, and a drag is a press in one
        // place and a pointer that ends up in another.
        while let Some(p) = self.options.pointer.get(self.pointed).copied() {
            if p.at > elapsed {
                break;
            }
            log::info!("pointer: {:?} at {},{}", p.what, p.x, p.y);
            self.cursor = Some((p.x, p.y));
            self.clicked |= p.what == PointerEdge::Press;
            self.pointed += 1;
        }
        // Taken before the run is borrowed, because the screens underneath want
        // it and it lives on the app rather than on any one of them.
        let cursor = self.cursor;
        // Scripted keys, before anything reads the input. A key carries the
        // character it types, the way a window keyboard event does, or it drives
        // nothing that reads text -- which is the menu, the chat line, every
        // form field and a macro's line in the settings.
        while let Some(k) = self.options.press.get(self.pressed).copied() {
            if k.at > elapsed {
                break;
            }
            match k.what {
                ScriptedEdge::Down | ScriptedEdge::Repeat => {
                    // Shift is read from what is held, so `--hold` on a Shift
                    // key makes the keys under it type their capitals -- which
                    // is the only way a scripted run can type the colon in a
                    // zone address.
                    let typed = if self.input.shift() {
                        shifted_char(k.key)
                    } else {
                        char_for(k.key)
                    };
                    let repeat = k.what == ScriptedEdge::Repeat;
                    if !repeat {
                        let into_password = matches!(
                            self.running.as_ref().map(|r| &r.screen),
                            Some(Screen::Login(ls))
                                if ls.login.focused() == crate::game::login::Field::Password
                        );
                        log::info!("{}", pressed_line(k.key, into_password));
                    }
                    let mut s = Stroke::press(k.key).repeated(repeat);
                    if let Some(c) = typed {
                        s = s.typing(c);
                    }
                    self.input.press(s);
                }
                ScriptedEdge::Up => self.input.release(k.key),
            }
            self.pressed += 1;
        }
        // The settings window, while it is open, has the keyboard and the
        // pointer: it takes this frame's keystrokes and click before the screen
        // underneath can, and the key table's actions are dropped so nothing
        // fires in the game when the window closes.
        if let Some(ui) = self.settings.as_mut() {
            let strokes = self.input.take_strokes();
            self.input.take_edges();
            let mut action = ui.input(&strokes, self.input.shift(), self.input.ctrl());
            if std::mem::take(&mut self.clicked)
                && action == UiAction::None
                && let Some((mx, my)) = cursor
            {
                action = ui.click(mx, my);
            }
            match action {
                UiAction::None => {}
                UiAction::Close => self.settings = None,
                UiAction::Save => self.save_settings(),
            }
        }
        let Some(run) = self.running.as_mut() else {
            return;
        };
        if self.options.autopilot {
            self.input.autopilot(run.started.elapsed().as_secs_f32());
        }

        // Login: wait for a choice.
        if let Screen::Login(ls) = &mut run.screen {
            ls.browser.pump();
            // The Remember line appears once the store has said it is there.
            self.vault.poll();
            // While the options are up they have the keyboard; the screen underneath
            // would otherwise take every character into whichever field has focus.
            let strokes = if self.settings.is_some() {
                self.input.drop_strokes();
                Vec::new()
            } else {
                self.input.take_strokes()
            };
            self.input.take_edges();
            // A click, against the regions the last frame drew. The keyboard is
            // untouched by this: clicking a field focuses it exactly as tabbing
            // to it does, so everything that worked before still does.
            let clicked = std::mem::take(&mut self.clicked);
            let pointed = if clicked && self.settings.is_none() {
                cursor.and_then(|(mx, my)| ls.spots.at(mx, my))
            } else {
                None
            };
            let choice = form_frame(
                FormParts {
                    login: &mut ls.login,
                    recall: &mut ls.recall,
                    browser: &mut ls.browser,
                    hold: &mut ls.hold,
                    guard: &mut ls.guard,
                },
                &self.vault,
                FormInput {
                    strokes: &strokes,
                    shift: self.input.shift(),
                    clicked,
                    pointed,
                    drawn_zones: &ls.drawn_zones,
                    enter_held: enter_held(&self.input),
                    now: std::time::Instant::now(),
                },
            );
            match choice {
                Some(Choice::Options) => {
                    self.settings = Some(SettingsUi::new(current_config(&self.options)));
                }
                Some(Choice::RefreshZones) => {
                    // Keeps the zones on screen while the directories are asked
                    // again; the line under the list says a refresh is running.
                    ls.browser.refresh(&self.options.directories);
                    // Whatever went wrong last time is not what is happening now,
                    // and an error on that line hides the refresh behind it.
                    ls.login.error = None;
                }
                None => {}
                Some(Choice::Quit) => {
                    event_loop.exit();
                    return;
                }
                Some(Choice::Sandbox) => {
                    // Kept for the way back, with what it knows of refusals.
                    run.front_end = Some(ls.login.clone());
                    let level = crate::game::default_map::default_map();
                    let audio = audio_wanted
                        .then(|| Audio::new(&self.dir, self.options.volume))
                        .flatten();
                    match Sandbox::new(&mut run.renderer, &self.dir, &level, 0, run.scale, audio) {
                        Ok(mut s) => {
                            s.macros = self.options.macros.clone();
                            s.blink = blink_log(&self.options);
                            s.palette = self.options.palette;
                            s.ui_scale_extra = self.options.ui_scale;
                            run.screen = Screen::Game(Box::new(s));
                        }
                        Err(e) => return self.fail(event_loop, e),
                    }
                }
                Some(Choice::Connect(mut opts)) => {
                    apply_settings(&self.options, &mut opts);
                    // Every Play is the player's: the form is kept as their
                    // last choice, a form the command line filled in included.
                    if let Some(path) = &self.options.login_file {
                        ls.login.save(path);
                    }
                    let size = run.window.inner_size();
                    let res = view_size(size.width, size.height, run.scale);
                    match Online::connect(&opts, res, &self.options.supplied) {
                        Ok(net) => {
                            self.zone_names = ls
                                .browser
                                .zones
                                .iter()
                                .map(|z| (z.address.clone(), z.name.clone()))
                                .collect();
                            let Screen::Login(ls) =
                                std::mem::replace(&mut run.screen, Screen::Empty)
                            else {
                                unreachable!()
                            };
                            let LoginScreen {
                                login, art, atlas, ..
                            } = *ls;
                            run.screen = Screen::Connecting(Box::new(Connecting {
                                net,
                                art,
                                atlas,
                                login: Some(login),
                                prompt: None,
                                guard: EnterGuard::default(),
                            }));
                        }
                        Err(e) => {
                            ls.login.error = Some(e);
                            ls.login.came_back(false, true);
                        }
                    }
                }
            }
        }

        // Connecting: pump until the arena is ready, then switch to the game.
        if let Screen::Connecting(conn) = &mut run.screen {
            conn.net.pump();
            // The zone has let the login in after offering to create the name:
            // the question is settled, and its box goes before it can be
            // answered -- a no would leave a zone that has let the player in.
            if conn.prompt.as_ref().is_some_and(Prompt::asks_to_create)
                && conn.net.new_account.is_none()
            {
                conn.prompt = None;
            }
            // The zone offered to create the name: ask the player, over this
            // screen, with the connection held open behind the box.
            if conn.prompt.is_none()
                && let Some((_, said)) = &conn.net.new_account
            {
                let cfg = conn.net.session.config();
                let note = (crate::game::login::beyond_ascii(&cfg.name)
                    || crate::game::login::beyond_ascii(&cfg.password))
                .then_some(crate::game::login::OLDER_BUILD_HINT);
                conn.prompt = Some(Prompt::new_account(said.as_deref(), note));
                conn.guard = EnterGuard::new(std::time::Instant::now(), enter_held(&self.input));
            }
            // The zone let us in and asks for its registration form: the same
            // box, and the arena waits behind it.
            if conn.prompt.is_none() && conn.net.registration {
                conn.prompt = Some(Prompt::registration());
                conn.guard = EnterGuard::new(std::time::Instant::now(), enter_held(&self.input));
            }
            let strokes = self.input.take_strokes();
            let strokes =
                conn.guard
                    .filter(&strokes, enter_held(&self.input), std::time::Instant::now());
            self.input.take_edges();
            let clicked = std::mem::take(&mut self.clicked);
            // Why the player is going back, when they are.
            let mut give_up = None;
            if let Some(prompt) = conn.prompt.as_mut() {
                let now = std::time::Instant::now();
                let mut answer = prompt.input(&strokes, self.input.shift(), now);
                if answer.is_none()
                    && clicked
                    && let Some((mx, my)) = cursor
                {
                    answer = prompt.click(mx, my, now);
                }
                match answer {
                    Some(Answer::Create) => {
                        conn.prompt = None;
                        conn.net.create_account();
                    }
                    Some(Answer::Cancel) => give_up = Some("No account was created.".to_string()),
                    Some(Answer::Send(form)) => {
                        conn.prompt = None;
                        conn.net.send_registration(&form);
                    }
                    // Continuum's other way out of its form: leave the zone.
                    Some(Answer::Disconnect) => {
                        give_up = Some("Disconnected from the zone.".to_string());
                    }
                    None => {}
                }
            } else if strokes
                .iter()
                .any(|s| s.first_press() == Some(KeyCode::Escape))
            {
                give_up = Some("Cancelled".to_string());
            }
            let failed = conn.net.error.clone();
            if give_up.is_some() || failed.is_some() {
                // Say so to the zone. Dropping the session sends nothing, and a
                // zone holding a login open for an answer would otherwise wait
                // out the timeout for one that is not coming.
                if failed.is_none() {
                    conn.net.disconnect();
                }
                // Back to the form if there was one; otherwise this was the whole run.
                let Screen::Connecting(conn) = std::mem::replace(&mut run.screen, Screen::Empty)
                else {
                    unreachable!()
                };
                let Connecting {
                    art,
                    atlas,
                    login,
                    net,
                    ..
                } = *conn;
                match (login, failed) {
                    (Some(mut login), err) => {
                        login.error = err.or(give_up);
                        // Refused as wrong: the saved password for this name
                        // is not offered again on this form, at any zone.
                        let recall = back_on_the_form(&mut login, net.login_end(), &self.vault);
                        run.screen = Screen::Login(Box::new(LoginScreen {
                            login,
                            art,
                            atlas,
                            browser: crate::game::zones::ZoneBrowser::open(
                                &self.options.directories,
                            ),
                            spots: Spots::default(),
                            recall,
                            hold: None,
                            drawn_zones: Vec::new(),
                            guard: EnterGuard::new(
                                std::time::Instant::now(),
                                enter_held(&self.input),
                            ),
                        }));
                    }
                    (None, Some(err)) => {
                        refused_with_no_form(
                            &mut run.front_end,
                            net.login_end(),
                            &self.options,
                            &self.vault,
                        );
                        return self.fail(event_loop, err);
                    }
                    (None, None) => {
                        if let Some(why) = give_up {
                            log::info!("{why}");
                        }
                        event_loop.exit();
                        return;
                    }
                }
            }
        }
        if let Screen::Connecting(conn) = &mut run.screen
            && conn.net.ready()
        {
            let Screen::Connecting(conn) = std::mem::replace(&mut run.screen, Screen::Empty) else {
                unreachable!()
            };
            // Kept for the way back: leaving the game returns to this form.
            let mut conn = *conn;
            // The zone has let us in. Under the name and zone on the form -- the
            // zone the player picked -- even when it redirected the login to
            // another server: that is the entry the player will pick next
            // time, and a redirect stays on the same billing network, so the
            // account is the same one.
            if let Some(login) = conn.login.as_mut() {
                let store = self.vault.store();
                let shown = conn.net.session.me().map(|p| p.name.clone());
                entered(
                    login,
                    store.as_ref(),
                    conn.net.session.admitted_with(),
                    shown.as_deref(),
                );
            }
            run.front_end = conn.login;
            let audio = if audio_wanted {
                Audio::new(&self.dir, self.options.volume)
            } else {
                None
            };
            match Sandbox::new_online(&mut run.renderer, &self.dir, conn.net, run.scale, audio) {
                Ok(mut s) => {
                    s.aim_bot = self.options.autopilot;
                    s.scripted = self.options.send.clone();
                    s.open_screen(self.options.open_screen);
                    // `--lvz` applies online too, so a zone's own file can be tried
                    // against a real arena (and so an arena change has something to
                    // tear down on a zone that serves none).
                    for path in &self.options.lvz {
                        match oss_assets::locate::read_file(path) {
                            Ok(data) => s.load_lvz(&path.display().to_string(), &data),
                            Err(e) => log::warn!("{e}"),
                        }
                    }
                    s.macros = self.options.macros.clone();
                    s.blink = blink_log(&self.options);
                    s.palette = self.options.palette;
                    s.ui_scale_extra = self.options.ui_scale;
                    run.screen = Screen::Game(Box::new(s));
                }
                Err(e) => return self.fail(event_loop, e),
            }
        }

        // The title follows the connection: set when it starts, again whenever
        // a redirect moves it to another zone, and back to the bare name when a
        // failed connection returns to the form.
        let zone = match &run.screen {
            Screen::Connecting(conn) => Some(conn.net.connection().0),
            Screen::Game(game) => game.zone_address(),
            _ => None,
        };
        if !matches!(self.options.mode, Mode::Replay(_)) {
            match zone {
                Some(zone) if self.titled.as_deref() != Some(zone) => {
                    run.window.set_title(&window_title(zone, &self.zone_names));
                    self.titled = Some(zone.to_owned());
                }
                None if self.titled.is_some() && matches!(run.screen, Screen::Login(_)) => {
                    run.window.set_title("Open SubSpace");
                    self.titled = None;
                }
                _ => {}
            }
        }

        let stars = match &mut run.screen {
            Screen::Game(game) => {
                if self.settings.is_none() {
                    // A click on the Esc menu becomes the keystroke that row
                    // answers to, put on the queue in front of everything the
                    // keyboard sent, so the menu reads it as a key and never
                    // learns a pointer was involved.
                    if std::mem::take(&mut self.clicked)
                        && let Some((mx, my)) = cursor
                        && let Some(stroke) = game.click(mx, my)
                    {
                        self.input.press(stroke);
                        // A click is a press and a release. Without the release
                        // the key stays held as far as the key table knows, and
                        // the real key does nothing until the window loses focus.
                        if let Some(key) = stroke.key {
                            self.input.release(key);
                        }
                    }
                    game.update(&mut self.input);
                } else {
                    // The world keeps running; your ship idles while the screen is open.
                    let mut idle = InputState::new(Default::default());
                    game.update(&mut idle);
                }
                // Play can be pressed before the store has said whether it
                // is there; the game goes on asking, as the form did. A
                // delete that waited for the answer goes once it is known.
                self.vault.poll();
                if let Some(login) = run.front_end.as_mut() {
                    hand_deletes_to_the_store(login, None, &self.vault);
                }
                password_changed_in_the_game(
                    &mut game.password_changed,
                    &mut run.front_end,
                    &self.options,
                    &self.vault,
                );
                if let Some(store) = self.vault.store() {
                    for said in remember::refusals_for_the_game(&store) {
                        game.message(said, color::YELLOW);
                    }
                }
                if game.leave {
                    let ended = game.login_end();
                    game.disconnect();
                    if let Err(e) = self.back_to_front_end(ended) {
                        return self.fail(event_loop, e);
                    }
                    return;
                }
                if std::mem::take(&mut game.open_settings) {
                    self.settings = Some(SettingsUi::new(current_config(&self.options)));
                }
                if std::mem::take(&mut game.screenshot_request) {
                    match screenshot_path(self.options.settings_path.as_deref()) {
                        Ok(path) => {
                            game.message(format!("Screenshot: {}", path.display()), color::GREEN);
                            run.renderer.capture = Some(path);
                        }
                        Err(e) => game.message(format!("Can't save a screenshot: {e}"), color::RED),
                    }
                }
                draw.then(|| {
                    let at = std::time::Instant::now();
                    let stars = game.draw(&mut run.renderer);
                    let took = at.elapsed();
                    run.renderer.perf().record(crate::gfx::Stage::Draw, took);
                    stars
                })
            }
            Screen::Connecting(_) | Screen::Login(_) if !draw => None,
            Screen::Login(ls) => {
                draw_start_screen(ls, &mut run.renderer, run.scale, cursor);
                None
            }
            Screen::Connecting(conn) => {
                let c = Canvas::new(
                    &conn.art,
                    conn.atlas,
                    run.renderer.size(),
                    run.scale,
                    (0.0, 0.0),
                );
                if let Some(prompt) = conn.prompt.as_mut() {
                    prompt.draw(&c, &mut run.renderer, cursor);
                } else {
                    draw_progress(&c, &mut run.renderer, &conn.net);
                }
                None
            }
            Screen::Empty => None,
        };

        if !draw {
            return;
        }
        let screenshot_due = self.options.screenshot.is_some()
            && run.started.elapsed().as_secs_f32() >= self.options.screenshot_at;
        if screenshot_due && !run.captured && run.renderer.capture.is_none() {
            run.renderer.capture = self.options.screenshot.clone();
            run.captured = true;
        }
        if let Some(ui) = self.settings.as_mut() {
            draw_settings(ui, &run.screen, &mut run.renderer, run.scale, cursor);
        }
        match run.renderer.render(stars, 0.0) {
            Ok(()) | Err(FrameError::Skip) => {}
            Err(FrameError::Fatal(e)) => return self.fail(event_loop, e),
        }
        run.renderer.perf().frame_done(frame_at.elapsed());
        if let Some(at) = self.options.quit_at
            && run.started.elapsed().as_secs_f32() >= at
        {
            log::info!("--quit-at {at}: leaving");
            leave_zone(&mut run.screen);
            event_loop.exit();
            return;
        }
        // A skipped frame (e.g. occluded window) keeps the capture pending.
        if run.captured && run.renderer.capture.is_none() {
            leave_zone(&mut run.screen);
            event_loop.exit();
            return;
        }
        run.window.request_redraw();
    }
}

fn load_art(dir: &AssetDirs, renderer: &mut Renderer) -> Result<(Art, TextureId), String> {
    let (art, (width, height), pixels) = art::load(dir, None)?;
    let atlas = renderer.create_texture(width, height, &pixels);
    Ok((art, atlas))
}

/// Draws the settings window over whichever screen opened it, with that
/// screen's artwork, at the pixel scale the pointer is measured in.
fn draw_settings(
    ui: &mut SettingsUi,
    screen: &Screen,
    r: &mut Renderer,
    scale: f32,
    cursor: Option<(f32, f32)>,
) {
    let (art, atlas) = match screen {
        Screen::Login(ls) => (&ls.art, ls.atlas),
        Screen::Connecting(conn) => (&conn.art, conn.atlas),
        Screen::Game(game) => game.artwork(),
        Screen::Empty => return,
    };
    let mut c = Canvas::new(art, atlas, r.size(), scale, (0.0, 0.0));
    // In the palette being chosen, so a player picking one for their eyes sees
    // it before saving it rather than after.
    c.tints = ui.cfg.palette.text_tints();
    ui.draw(&c, r, cursor);
}

/// The lines the client logs at start about its security: the mechanisms it
/// supports, weakest first, and the order `auto` tries them in. Both are read
/// from [`Options::supplied`]'s mechanisms.
pub fn startup_lines(options: &Options) -> [String; 2] {
    oss_session::security::startup_lines(&options.supplied.mechanisms)
}

/// What the settings window opens on: the settings file's own values, never the
/// command line's (see [`Options::saved`]).
fn current_config(o: &Options) -> crate::config::Config {
    o.saved.clone()
}

impl App {
    fn save_settings(&mut self) {
        let Some(ui) = self.settings.as_mut() else {
            return;
        };
        let cfg = ui.cfg.clone();
        self.options.saved = cfg.clone();
        let path = self.options.settings_path.clone();
        ui.status = Some(match &path {
            Some(p) => match std::fs::write(p, cfg.to_text(&self.options.supplied.mechanisms)) {
                Ok(()) => {
                    ui.mark_saved();
                    format!("Saved to {}", p.display())
                }
                Err(e) => format!("Couldn't save: {e}"),
            },
            None => {
                ui.mark_saved();
                "No settings folder; applied for this session only".into()
            }
        });
        // Apply what can change now.
        let o = &mut self.options;
        o.scale = cfg.scale;
        o.middle_scales = Some(cfg.middle_scales);
        o.vsync = cfg.vsync;
        o.mute = cfg.mute;
        o.volume = cfg.volume;
        o.player_name = cfg.name.clone();
        o.bindings = cfg.bindings.clone();
        o.macros = cfg.macros.clone();
        o.palette = cfg.palette;
        o.ui_scale = cfg.ui_scale;
        o.pad = cfg.pad.clone();
        self.input.set_bindings(cfg.bindings.clone());
        self.input.set_pad_bindings(cfg.pad.clone());
        if let Some(run) = self.running.as_mut() {
            if cfg.fullscreen != o.fullscreen {
                run.window.set_fullscreen(
                    cfg.fullscreen
                        .then_some(winit::window::Fullscreen::Borderless(None)),
                );
            }
            // "From display" means take it from the display, which is a value
            // to work out now, not a setting to skip. Skipping it is what made
            // choosing 0 look as though it did nothing: the old scale stayed
            // until the next start. The same function the first frame used, so
            // the two cannot answer differently.
            let wanted = wanted_scale(cfg.scale, run.window.scale_factor());
            run.scale = wanted;
            run.renderer.set_middle_scales(cfg.middle_scales);
            if let Screen::Game(game) = &mut run.screen {
                game.apply_settings(
                    Some(wanted),
                    cfg.volume,
                    cfg.macros.clone(),
                    cfg.palette,
                    cfg.ui_scale,
                );
            }
        }
        self.options.fullscreen = cfg.fullscreen;
    }
}

/// The pixel scale to run at: the one that was chosen, or the display's own
/// where nothing was.
///
/// `None` is the settings window's "from display" (0 in the file). It is a
/// value to resolve, not a setting to leave alone -- treating it as the latter
/// is what made choosing 0 appear to do nothing, because the old scale simply
/// stayed.
/// Used both for the first frame and when the settings are saved, so the two
/// cannot disagree.
///
/// The display's own factor is taken to the nearest quarter, not to a whole
/// number: a display at 150% runs at 1.5, where it used to be rounded up to 2.
/// That is also what Windows does to a program that knows nothing of display
/// scaling, which is every client of the original game's day: it draws one
/// pixel per pixel and Windows stretches the window by the display's factor.
/// A display at 100% runs at 1, one screen pixel to a game pixel, which is how
/// both original clients draw.
fn wanted_scale(chosen: Option<f32>, display_factor: f64) -> f32 {
    let scale = chosen.unwrap_or_else(|| crate::config::to_quarter(display_factor as f32));
    crate::config::to_quarter(scale).clamp(1.0, crate::config::SCALE_MAX)
}

/// The size of the view in game pixels, as the zone is told it at entry: the
/// window's size over the pixel scale. The game screen uses it too, for the
/// size that goes with the next arena entry, so the two always agree.
pub(crate) fn view_size(width: u32, height: u32, scale: f32) -> (u16, u16) {
    let s = scale.max(1.0);
    (
        (width as f32 / s).min(f32::from(u16::MAX)) as u16,
        (height as f32 / s).min(f32::from(u16::MAX)) as u16,
    )
}

/// A new screenshot file: `screenshots/oss-YYYY-MM-DD-HHMMSS.png` beside the
/// settings file (or in the current folder).
fn screenshot_path(settings: Option<&std::path::Path>) -> std::io::Result<PathBuf> {
    let dir = settings
        .and_then(std::path::Path::parent)
        .map_or_else(|| PathBuf::from("screenshots"), |d| d.join("screenshots"));
    std::fs::create_dir_all(&dir)?;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let stamp = utc_stamp(secs);
    for n in 0..100 {
        let name = if n == 0 {
            format!("oss-{stamp}.png")
        } else {
            format!("oss-{stamp}-{n}.png")
        };
        let path = dir.join(name);
        if !path.exists() {
            return Ok(path);
        }
    }
    Err(std::io::Error::other("too many screenshots this second"))
}

/// `YYYY-MM-DD-HHMMSS` (UTC) for seconds since 1970.
fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Days to civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// How wide the start-up screen is, in characters of the 8x12 font.
const START_COLS: f32 = 72.0;
/// The profile and ships take the left of it; the zone list has the rest.
const START_LEFT_COLS: f32 = 30.0;

/// Colour for a zone's round trip, banded good / usable / poor, as the originals
/// coloured them. A zone that has not answered is dimmed rather than coloured: no
/// answer is not the same as a bad answer.
///
/// The exact thresholds the original used are not recorded here, so these are picked
/// to be useful against what live zones actually return — the ones measured today sat
/// between 72 and 115 ms. The fidelity point is that the column is coloured at all.
fn ping_color(ping_ms: Option<u32>) -> u32 {
    match ping_ms {
        None => color::DARK_RED,
        Some(ms) if ms <= 100 => color::GREEN,
        Some(ms) if ms <= 250 => color::YELLOW,
        Some(_) => color::RED,
    }
}

/// The start-up screen: profile, ship, zone list and the way through to the
/// options, on one screen.
///
/// Continuum's start-up screen is a single skinned window carrying all of that --
/// its skin format names `profile`, `ship1`..`ship8`, `spectate`, `zones`, `trace`,
/// `play`, `quit`, `macros`, `keydefs` and `options` as hot spots on one surface --
/// where this client had three screens and made the player walk between them. The
/// art of that window is Continuum's own and not ours to copy, so this is its
/// arrangement drawn in the box the game draws for itself.
fn draw_start_screen(
    ls: &mut LoginScreen,
    r: &mut Renderer,
    scale: f32,
    cursor: Option<(f32, f32)>,
) {
    let c = Canvas::new(&ls.art, ls.atlas, r.size(), scale, (0.0, 0.0));
    let (login, b) = (&ls.login, &ls.browser);
    let focus = login.focused();
    // The regions are collected here, as each thing is drawn, so what a pointer
    // can click is the same rectangle a player can see. Last frame's are thrown
    // away first.
    let spots = &mut ls.spots;
    spots.clear();
    let hovered = |rect: Rect| cursor.is_some_and(|(mx, my)| rect.holds(mx, my));

    let w = START_COLS * 8.0;
    let left_w = START_LEFT_COLS * 8.0;
    let list_x_off = left_w + 16.0;
    let list_w = w - list_x_off;

    // Tall enough for whichever column needs more, and for a list worth reading.
    let rows = b.zones.len().clamp(8, 14);
    let list_h = 14.0 + rows as f32 * 12.0;
    // Heading, the profile lines (four, or five with Remember), the gap, the
    // ship heading, and the ship grid: three rows of forty, the third of them
    // spectator's own cell.
    let profile_lines = login
        .fields()
        .iter()
        .filter(|f| profile_label(**f).is_some())
        .count() as f32;
    let left_h = 14.0 + profile_lines * 14.0 + 10.0 + 14.0 + 3.0 * 40.0;
    let body_h = list_h.max(left_h);
    // The foot carries the zone's blurb, two lines for anything that went wrong,
    // and the two key lines.
    let h = 20.0 + body_h + 68.0;
    let x = ((c.view_w - w) / 2.0).floor();
    let top = ((c.view_h - h) / 2.0).floor().max(4.0);

    c.panel(r, x, top, w, h);
    c.text_center(
        r,
        x + w / 2.0,
        top + 1.0,
        color::GREEN,
        "-= Open SubSpace =-",
    );
    c.separator(r, x, top + 13.0, w);

    // --- Profile -------------------------------------------------------------------
    let mut y = top + 20.0;
    c.text(r, x + 4.0, y, color::DARK_RED, "Profile");
    y += 14.0;
    let value_x = x + 4.0 + 10.0 * 8.0;
    for &field in login.fields() {
        let Some(label) = profile_label(field) else {
            continue;
        };
        let row = Rect::new(x + 2.0, y - 1.0, left_w - 4.0, 13.0);
        // Remember answers only to its own label and tick box, not to the rest
        // of its line: a click there unticks, and unticking deletes.
        let hit = if field == crate::game::login::Field::Remember {
            let text_w = value_x - x + login.value(field).chars().count() as f32 * 8.0;
            Rect::new(row.x, row.y, text_w.min(row.w), row.h)
        } else {
            row
        };
        spots.add(hit, Spot::Field(field));
        if focus == field || hovered(hit) {
            c.color_rect(r, ui_color::HIGHLIGHT, row.x, row.y, row.w, row.h);
        }
        c.text(r, x + 4.0, y, color::GREEN, label);
        let mut value = login.value(field);
        if focus == field && field != crate::game::login::Field::Remember {
            value.push('_');
        }
        let max = ((left_w - 4.0 - (value_x - x)) / 8.0).max(1.0) as usize;
        let shown: String = if value.chars().count() > max {
            value.chars().skip(value.chars().count() - max).collect()
        } else {
            value
        };
        c.text(r, value_x, y, color::WHITE, &shown);
        y += 14.0;
    }

    // --- Ships, as the originals show them: the ships themselves ------------------
    y += 10.0;
    // The heading names the chosen ship beside it, and that word -- "Spectator",
    // when you are spectating -- is the only place on this screen the choice
    // appears in writing, so it is the first thing a pointer goes for. It was
    // not a region at all: the click landed on nothing, changed nothing and said
    // nothing, which is what "you can't directly click Spectator" was. It takes
    // the focus now, exactly as clicking a line of the profile does.
    let ship_row = Rect::new(x + 2.0, y - 1.0, left_w - 4.0, 13.0);
    spots.add(ship_row, Spot::Field(crate::game::login::Field::Ship));
    if focus == crate::game::login::Field::Ship || hovered(ship_row) {
        c.color_rect(
            r,
            ui_color::HIGHLIGHT,
            ship_row.x,
            ship_row.y,
            ship_row.w,
            ship_row.h,
        );
    }
    c.text(r, x + 4.0, y, color::DARK_RED, "Ship");
    c.text(
        r,
        x + 4.0 + 6.0 * 8.0,
        y,
        if focus == crate::game::login::Field::Ship {
            color::YELLOW
        } else {
            color::WHITE
        },
        ship_title(login.ship),
    );
    y += 14.0;
    let pitch = 56.0;
    let cols = Login::SHIP_COLUMNS;
    // The eight ships and spectator, as one grid of nine cells.
    //
    // Spectator used to be a line of text under the grid reading `S = Spectator`:
    // the same choice the eight beside it offer as a picture you click, offered
    // instead as a keystroke to type. Two kinds of thing for one action, and the
    // one that looks like a label is the one that is not. Worse, the key it named
    // was never implemented here -- nothing on this screen answered to S -- so the
    // one instruction it did give was false.
    for slot in 0..=cols * 2 {
        let (row, col) = ((slot / cols) as f32, (slot % cols) as f32);
        let (sx, sy) = (x + 6.0 + col * pitch, y + row * 40.0);
        // `ship1`..`ship8` and `spectate`: the skin's own hot spots, and the
        // reason this screen was never meant to be driven from the keyboard.
        let spectate = slot == cols * 2;
        let kind = if spectate {
            oss_session::SPECTATOR
        } else {
            slot
        };
        let box_ = Rect::new(sx - 2.0, sy - 2.0, 40.0, 40.0);
        spots.add(
            box_,
            if spectate {
                Spot::Spectate
            } else {
                Spot::Ship(slot)
            },
        );
        if login.ship == kind || hovered(box_) {
            c.color_rect(r, ui_color::HIGHLIGHT, box_.x, box_.y, box_.w, box_.h);
        }
        if spectate {
            // There is no spectator sprite to draw -- the whole point is that
            // there is no ship -- so the cell carries the word instead, in the
            // same box, the same size, with the same highlight.
            c.text_center(r, box_.x + box_.w / 2.0, sy + 12.0, color::WHITE, "SPEC");
        } else {
            c.ui(r, ls.art.ship(slot, 0), sx, sy, None, [1.0; 4]);
        }
    }

    // --- Zones ---------------------------------------------------------------------
    let lx = x + list_x_off;
    let mut ly = top + 20.0;
    // `zones`: the whole list, so the wheel can stand in for `zoneup`/`zonedown`.
    spots.set_list(Rect::new(lx - 2.0, ly - 1.0, list_w + 2.0, body_h));
    let head = Rect::new(lx - 2.0, ly - 1.0, list_w + 2.0, 13.0);
    spots.add(head, Spot::Field(crate::game::login::Field::Zones));
    if focus == crate::game::login::Field::Zones || hovered(head) {
        c.color_rect(r, ui_color::HIGHLIGHT, head.x, head.y, head.w, head.h);
    }
    c.text(r, lx, ly, color::DARK_RED, "Zone");
    c.text_right(r, x + w - 4.0, ly, color::DARK_RED, "Players  Ping");
    ly += 14.0;
    let first = b.selected.saturating_sub(rows - 1);
    ls.drawn_zones.clear();
    let name_chars = ((list_w - 18.0 * 8.0) / 8.0).max(4.0) as usize;
    for (i, z) in b.zones.iter().enumerate().skip(first).take(rows) {
        let row = Rect::new(lx - 2.0, ly - 1.0, list_w + 2.0, 12.0);
        spots.add(row, Spot::Zone(i));
        ls.drawn_zones.push((i, z.address.clone()));
        if i == b.selected || hovered(row) {
            c.color_rect(r, ui_color::HIGHLIGHT, row.x, row.y, row.w, 13.0);
        }
        let name: String = z.name.chars().take(name_chars).collect();
        c.text(r, lx, ly, color::WHITE, &name);
        // Players and ping are drawn separately so the ping can carry its own
        // colour, as SubSpace and Continuum did.
        c.text_right(
            r,
            x + w - 4.0 - 6.0 * 8.0,
            ly,
            color::WHITE,
            &format!("{:>7}", z.players),
        );
        let ping = z.ping_ms.map_or_else(|| "-".to_string(), |p| p.to_string());
        c.text_right(
            r,
            x + w - 4.0,
            ly,
            ping_color(z.ping_ms),
            &format!("{ping:>4}"),
        );
        ly += 12.0;
    }

    // --- The foot: what the selected zone is, then what to press -------------------
    let foot = top + 20.0 + body_h;
    c.separator(r, x, foot, w);
    let width = (w / 8.0 - 1.0) as usize;
    let described: String = b
        .zones
        .get(b.selected)
        .map(|z| z.description.as_str())
        .unwrap_or_default()
        .chars()
        .take(width)
        .collect();
    c.text(r, x + 4.0, foot + 6.0, color::GREEN, &described);

    // The key lines are buttons as well as reminders. Continuum's `play`, `quit`
    // and `options` are visible buttons on its own start-up screen; ours were a
    // line of footer text, which is why the options could be in the client for a
    // week without the person who asked for them finding them.
    let lines: [&[(&str, Option<Spot>)]; 2] = [
        &[
            ("Enter = Play", Some(Spot::Play)),
            ("Tab/arrows = Move", None),
            ("F2 = Options", Some(Spot::Options)),
        ],
        &[
            ("F3 = Zone Refresh", Some(Spot::RefreshZones)),
            ("F5 = Sandbox", Some(Spot::Sandbox)),
            ("Esc = Quit", Some(Spot::Quit)),
        ],
    ];
    for (n, items) in lines.iter().enumerate() {
        let ky = foot + 44.0 + n as f32 * 12.0;
        // Four spaces between items, which is the spacing these two lines were
        // written with when they were one string each.
        let total: f32 = items
            .iter()
            .map(|(t, _)| t.chars().count() as f32 * 8.0)
            .sum::<f32>()
            + 32.0 * (items.len() - 1) as f32;
        let mut kx = (x + w / 2.0 - total / 2.0).floor();
        for (text, spot) in items.iter() {
            let tw = text.chars().count() as f32 * 8.0;
            if let Some(spot) = *spot {
                let rect = Rect::new(kx - 2.0, ky - 1.0, tw + 4.0, 13.0);
                spots.add(rect, spot);
                if hovered(rect) {
                    c.color_rect(r, ui_color::HIGHLIGHT, rect.x, rect.y, rect.w, rect.h);
                }
            }
            c.text(r, kx, ky, color::YELLOW, text);
            kx += tw + 32.0;
        }
    }

    // The second line is whichever matters most: what went wrong, what the
    // pointer is over, or how the zone list is getting on. The middle one is the
    // job Continuum's `infobox` does, in the place it does it. Drawn after the
    // key lines so that their regions are in before this asks what is under the
    // pointer.
    let hint = cursor.and_then(|(mx, my)| spots.at(mx, my)).map(Spot::hint);
    let (second, colour) = match (&login.error, hint) {
        (Some(err), _) => (err.as_str(), color::RED),
        // While a directory is still being waited on, how the list is getting on
        // beats what the pointer is over. Clicking "F3 = Zone Refresh" leaves the
        // pointer on the button, so the button's own description would otherwise
        // sit there for the whole fetch and the refresh would have no answer at
        // all -- which is the half of this the wording never fixed.
        (None, Some(hint)) if !b.busy() => (hint, color::YELLOW),
        (None, _) => (b.status.as_str(), color::WHITE),
    };
    // Wrapped, not cut. A refused connection explains itself in a sentence and a
    // half -- "the zone didn't prove the key on record; remove its line from
    // known_servers.txt" -- and truncating that at the panel edge throws away the
    // half that says what to do about it.
    for (i, line) in crate::game::chat::wrap(second, width, true)
        .iter()
        .take(2)
        .enumerate()
    {
        c.text(r, x + 4.0, foot + 18.0 + i as f32 * 12.0, colour, line);
    }
}

/// The connecting screen while nothing is being asked: where the connection has
/// got to, how to give up, and a bar for the arena's downloads.
fn draw_progress(c: &Canvas, r: &mut Renderer, net: &Online) {
    let lines = [net.status.as_str(), "", "Esc to give up"];
    for (i, line) in lines.iter().enumerate() {
        let x = ((c.view_w - line.len() as f32 * 8.0) / 2.0).floor();
        let y = (c.view_h / 2.0 - 20.0 + i as f32 * 14.0).floor();
        c.text(
            r,
            x,
            y,
            if i == 0 { color::GREEN } else { color::WHITE },
            line,
        );
    }
    // The bar, in the gap under the status line, filled by how much of the
    // arena's content has arrived (counted in bytes).
    if let Some(done) = net.progress {
        let w = (c.view_w * 0.5).clamp(80.0, 320.0).floor();
        let x = ((c.view_w - w) / 2.0).floor();
        let y = (c.view_h / 2.0 - 20.0 + 14.0 + 3.0).floor();
        c.rect(r, x, y, w, 6.0, [0.15, 0.15, 0.2, 1.0]);
        c.rect(
            r,
            x,
            y,
            (w * done.clamp(0.0, 1.0)).floor(),
            6.0,
            [0.25, 0.8, 0.35, 1.0],
        );
    }
}

/// The label for a field of the profile block, or `None` for the fields that are
/// drawn as something other than a line of text.
fn profile_label(field: crate::game::login::Field) -> Option<&'static str> {
    use crate::game::login::Field;
    match field {
        Field::Name | Field::Password | Field::Remember | Field::Arena | Field::Server => {
            Some(field.label())
        }
        Field::Ship | Field::Zones => None,
    }
}

/// The selected ship's name, for the line under the ships.
fn ship_title(ship: u8) -> &'static str {
    const NAMES: [&str; 8] = [
        "Warbird",
        "Javelin",
        "Spider",
        "Leviathan",
        "Terrier",
        "Weasel",
        "Lancaster",
        "Shark",
    ];
    NAMES.get(ship as usize).copied().unwrap_or("Spectator")
}

/// The parts of a connection that come from the settings file rather than from the
/// command line or the form. Both ways into a zone go through here, so neither can
/// be given a different set by accident.
fn apply_settings(o: &Options, opts: &mut ServerOptions) {
    opts.security = o.security.clone();
    opts.known_servers = known_servers_path(o);
    opts.identities = identities_path(o);
    opts.machine_id_file = o
        .settings_path
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|d| d.join(oss_session::machine::MACHINE_ID_FILE));
}

/// The blink log, if it was asked for: its lines go to the log and to
/// [`BLINK_LOG_FILE`] beside the settings file.
pub(crate) fn blink_log(o: &Options) -> Option<crate::game::blink_log::BlinkLogFile> {
    let path = o
        .settings_path
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|d| d.join(BLINK_LOG_FILE));
    o.blink_log
        .then(|| crate::game::blink_log::BlinkLogFile::open(path.as_deref()))
}

/// The blink log's file, in the settings folder.
pub const BLINK_LOG_FILE: &str = "blink-log.txt";

/// `identities.txt` beside the settings file for your OpenSec identity keys, unless
/// identities are off.
fn identities_path(o: &Options) -> Option<PathBuf> {
    let dir = o.settings_path.as_deref()?.parent()?;
    o.identity.then(|| dir.join("identities.txt"))
}

/// The parts of the start-up screen that one frame of it works on.
struct FormParts<'a> {
    login: &'a mut Login,
    recall: &'a mut remember::Recall,
    browser: &'a mut crate::game::zones::ZoneBrowser,
    hold: &'a mut Option<remember::Hold>,
    guard: &'a mut EnterGuard,
}

/// One frame's worth of the player, for the start-up screen.
struct FormInput<'a> {
    strokes: &'a [Stroke],
    shift: bool,
    /// The pointer was clicked this frame.
    clicked: bool,
    /// What the click landed on, against the regions the last frame drew.
    pointed: Option<Spot>,
    /// The zone rows the last frame drew, as [`LoginScreen::drawn_zones`].
    drawn_zones: &'a [(usize, String)],
    /// Enter is down now, for [`EnterGuard`].
    enter_held: bool,
    now: std::time::Instant,
}

/// One frame of the start-up screen, in the order it must happen: the
/// password store's side, the zone list's keys, the click, the form's keys,
/// then everything that stands between a Play and the zone. Says what the
/// player chose. A Play waits for the saved password only when the player
/// pressed Enter or clicked Play for it: nothing else makes one.
///
/// A function of its own so that tests drive the real order, not a copy of it.
fn form_frame(f: FormParts<'_>, vault: &remember::Vault, input: FormInput<'_>) -> Option<Choice> {
    let FormParts {
        login,
        recall,
        browser,
        hold,
        guard,
    } = f;
    let FormInput {
        strokes,
        shift,
        clicked,
        pointed,
        drawn_zones,
        enter_held,
        now,
    } = input;
    let strokes = &guard.filter(strokes, enter_held, now)[..];
    // The name and zone as the frame begins: what the mouse wheel, or
    // anything else between frames, left on the form. A waiting Play is
    // checked against this as well as against the form after this frame's
    // keys, so a change that a later key walks back is still seen.
    let named_at_start = login.place();
    login.set_vault(vault.store().is_some());
    // A password filled in or brought back for one name and zone leaves when
    // they change, whether or not this machine has a password store.
    recall.follow(login);
    if let Some(store) = vault.store() {
        // Deletes the store refused before go first, ahead of any lookup.
        remember::retry_owed(login, Some(recall), &store);
        remember::read_news(&store, login);
        recall.tick(login, &store, now);
    }
    // What the player saw when they clicked or pressed Space on Remember.
    let fresh_tick = recall.just_filled(now) && login.remember;
    let remember_for = login.remember_for.clone();
    match pointed {
        Some(Spot::Field(field)) => {
            login.focus_on(field);
            if field == crate::game::login::Field::Remember {
                login.toggle_remember();
            }
        }
        // Picking a ship takes the focus with it, so that choosing
        // the one you already have still shows something: the
        // heading's name turns yellow and its line lights up.
        // Without that, clicking Spectator while already
        // spectating set spectator to spectator and the screen
        // said nothing at all -- which is indistinguishable from a
        // click that missed.
        Some(Spot::Ship(kind)) => {
            login.ship = kind;
            login.focus_on(crate::game::login::Field::Ship);
        }
        Some(Spot::Spectate) => {
            login.ship = oss_session::SPECTATOR;
            login.focus_on(crate::game::login::Field::Ship);
        }
        // The zone drawn in that row when the player saw it, wherever pings
        // have moved it since.
        Some(Spot::Zone(row)) => {
            if let Some((_, address)) = drawn_zones.iter().find(|(i, _)| *i == row) {
                if let Some(now_at) = browser.zones.iter().position(|z| z.address == *address) {
                    browser.select(now_at);
                }
                login.focus_zones();
                login.server.clone_from(address);
                login.error = None;
            }
        }
        Some(Spot::RefreshZones)
        | Some(Spot::Play)
        | Some(Spot::Quit)
        | Some(Spot::Options)
        | Some(Spot::Sandbox)
        | None => {}
    }
    // The click first, and in a frame with a click the list takes no keys: a
    // click acts on the form the player saw -- a row, Play, the Remember box
    // -- and a walking key in the same frame (a held Down repeating, say)
    // would otherwise move the zone from under it.
    // The list owns Up/Down and the rest of its keys while it has the focus.
    // Whichever row they walk to fills in the Zone field; a key that only
    // passes through the list, Tab above all, leaves the field alone. Enter
    // and Esc belong to the screen, and the form below answers them.
    if pointed.is_none() && login.focused() == crate::game::login::Field::Zones {
        browser.form_keys(login, strokes);
    }
    let mut choice = match pointed {
        // The four that are choices rather than changes go through the
        // same door the keys do, so neither can do something the other
        // cannot.
        // Keys that came in the same frame as the click go in first: the
        // last letter typed before clicking is part of the password.
        Some(Spot::Play) => {
            let _ = login.input(strokes, shift);
            if guard.holds(now) {
                log::info!("Play clicked as the form changed: held back");
                None
            } else {
                login.play()
            }
        }
        Some(Spot::Quit) => Some(Choice::Quit),
        Some(Spot::Options) => Some(Choice::Options),
        Some(Spot::Sandbox) => Some(Choice::Sandbox),
        Some(Spot::RefreshZones) => Some(Choice::RefreshZones),
        _ => login.input(strokes, shift),
    };
    // A tick the store has only just set was not there when the player aimed
    // at the box: a click or Space on it then confirms it, rather than
    // unticking it and deleting the password it has just filled in.
    if fresh_tick && !login.remember && login.take_back_forget() {
        login.remember = true;
        login.remember_for = remember_for;
    }
    // A waiting Play gives way to the player's next key or click: the
    // form is theirs from then on. Without this, a character typed while
    // it waited filled the box, and the Play went off with that one
    // character as the password. The OS repeating a key still held is
    // not a next key, or a held Enter would cancel its own Play.
    if hold.is_some() && remember::Hold::interrupted(clicked, strokes) {
        *hold = None;
        login.error = None;
    }
    // A Play waiting for the saved password, made for one name and zone,
    // does not go to another: a key the OS repeats can walk the zone list
    // without taking the Play back, and the Play would otherwise go to the
    // zone walked to, which the player never pressed Play for. Nor does it
    // survive the form naming anything else at any moment it waited: the
    // wheel can move the zone between frames, the store fill the box as the
    // next frame begins, and a repeating key walk back before this check.
    if hold
        .as_ref()
        .is_some_and(|h| h.account != login.place() || h.account != named_at_start)
    {
        log::info!("the name or zone changed while Play waited: Play is dropped");
        *hold = None;
        login.error = None;
    }
    // A password filled in for one zone never goes to another: the zone
    // may have changed in this very frame, after the store's last look.
    // Play is then made again from the form as it now stands.
    if matches!(choice, Some(Choice::Connect(_))) && recall.follow(login) {
        choice = login.play();
    }
    // Play with the password box empty while the store may still be
    // looking up a saved password for this name: wait for it.
    if matches!(choice, Some(Choice::Connect(_))) && remember::Hold::needed(login, recall, vault) {
        log::info!("Play waits for the password store to look up a saved password");
        *hold = Some(remember::Hold::new(now, login.place()));
        login.error = Some("Looking for a saved password...".into());
        choice = None;
    }
    let mut waited = false;
    if choice.is_none()
        && let Some(waiting) = hold.clone()
        && waiting.verdict(login, recall, vault, now) == remember::Verdict::Play
    {
        waited = true;
        *hold = None;
        // As for a Play pressed this frame: a password filled in for
        // another name or zone leaves the box before anything goes.
        recall.follow(login);
        choice = login.play();
    }
    // The client never sends an empty password: a zone counts one as a wrong
    // try towards its lock-out, and an account with a saved password has a
    // password. Play with an empty box stays on the form and says why --
    // whatever emptied it, the player, a change of zone, or a store that did
    // not answer.
    if let Some(Choice::Connect(o)) = &choice
        && !oss_session::password_is_sendable(&o.password)
    {
        // Could not read it: the store answered with an error, or a Play
        // that waited for it gave up with no answer at all.
        let unread = recall.unreadable(login) || (waited && recall.answer_for(login).is_none());
        login.error = Some(if unread {
            "Couldn't read your saved password; type it".into()
        } else {
            "Enter your password".into()
        });
        login.focus_on(crate::game::login::Field::Password);
        choice = None;
    }
    // Where the password about to go came from -- never the password, nor
    // its length -- so a log of refusals says which password each one was.
    if matches!(choice, Some(Choice::Connect(_))) {
        log::info!("login password: {}", login.password_source());
    }
    // Unticking Remember deletes the saved password. Done last in the frame,
    // whatever else it chose -- a Play in the same frame included, after which
    // this screen would not run again -- and before the store can next be
    // asked, so a lookup can never be queued ahead of the delete.
    hand_deletes_to_the_store(login, Some(recall), vault);
    choice
}

/// Hands the store any delete the form has asked for -- an untick, a saved
/// password a zone has just refused, or a check of a typed one against it --
/// at once, so that one asked for in the last frame before the window closes
/// is waited for at exit ([`remember::finish_pending`]).
///
/// Each is noted as owed first, in `login.ini` and on the form
/// ([`Login::note_deletes`]), and the store's answer settles the note. One
/// the store never answers -- stuck on an unlock prompt, or the program
/// closed or killed before it did -- stays owed, and the next start deletes
/// the name's saved password before anything is looked up.
///
/// While the machine is still being asked whether it has a store, the
/// request stays on the form, noted, for the next frame or the exit to hand
/// over once it is known. With no store this run -- none on this machine, or
/// one that did not answer in time -- it stays owed, for the first start with
/// one.
fn hand_deletes_to_the_store(
    login: &mut Login,
    recall: Option<&mut remember::Recall>,
    vault: &remember::Vault,
) {
    login.note_deletes();
    if matches!(vault, remember::Vault::Asking(..)) {
        return;
    }
    if let Some(who) = login.take_forget() {
        if let Some(recall) = recall {
            recall.forgot(&who);
        }
        match vault.store() {
            Some(store) => {
                remember::forget(&store, who, remember::Note::opened(login));
            }
            None => login.owe_delete(&who),
        }
    }
    if let Some((who, refused)) = login.take_forget_if() {
        match vault.store() {
            Some(store) => {
                remember::forget_if_refused(&store, who, refused, remember::Note::opened(login));
            }
            None => login.owe_delete(&who),
        }
    }
}

/// The form a run comes back to when it never passed through one -- started
/// straight into a zone from the command line: made from the settings and
/// from what the run was playing, which [`Login::load`] lays over the file,
/// the same way it does at start-up.
fn form_for_run(options: &Options) -> Login {
    let base = match &options.mode {
        Mode::Zone(z) | Mode::Login(z) => z.clone(),
        _ => Box::new(Login::default().into_base()),
    };
    let mut l = Login::load(
        options.login_file.as_deref(),
        options.player_name.as_deref(),
        base,
    );
    if let Mode::Zone(opts) = &options.mode {
        l.ship = opts.ship;
    }
    l
}

/// Takes the game's word that a new password went to the zone
/// ([`Sandbox::password_changed`]) and acts on it once.
///
/// A run that went straight into the zone has no form yet: the one it will
/// come back to is made now, so the change reaches it, and the store, all
/// the same.
fn password_changed_in_the_game(
    changed: &mut bool,
    front_end: &mut Option<Login>,
    options: &Options,
    vault: &remember::Vault,
) {
    if std::mem::take(changed) {
        let login = front_end.get_or_insert_with(|| form_for_run(options));
        a_new_password_was_sent(login, vault);
    }
}

/// A run that went straight into a zone did not get in, and ends: there is
/// no form to go back to. A wrong password from the zone it picked still
/// deletes a saved password that is the same one, as the form would
/// ([`back_on_the_form`]), so a later start without `--password` does not
/// send it once more. The form made for that is kept with the run, so a
/// delete waiting for the store is handed over before the program ends.
fn refused_with_no_form(
    front_end: &mut Option<Login>,
    ended: LoginEnd,
    options: &Options,
    vault: &remember::Vault,
) {
    let login = front_end.get_or_insert_with(|| form_for_run(options));
    back_on_the_form(login, ended, vault);
}

/// The game has sent the zone a new password for the player: the form's box
/// empties, and the password saved for its name is deleted at once.
fn a_new_password_was_sent(login: &mut Login, vault: &remember::Vault) {
    log::info!("a new password went to the zone: the saved one for this name is deleted");
    login.password_changed();
    hand_deletes_to_the_store(login, None, vault);
}

/// The form comes back after a login made from it: what it carries is
/// brought up to date ([`Login::came_back`]), and the screen's link to the
/// password store starts afresh. Both places the form comes back go through
/// here, with how the login on the connection ended: from a login that did
/// not get in, and from the game -- where a redirect followed in the game can
/// have ended in a refusal from the server it led to.
///
/// Only [`login_code::BAD_PASSWORD`](oss_proto::s2c::login_code::BAD_PASSWORD)
/// says the password was wrong. A zone that has locked a name out after too
/// many wrong passwords refuses every later login the same way, the right
/// password included (SSC answers "busy" with its own words), so that proves
/// nothing about this one; nor does any other code, a timeout or a cancel.
///
/// A refusal from a server the zone sent the connection on to is still a
/// wrong password for this form: the box empties and the saved password is
/// not offered again here. Only the zone the player picked can say its saved
/// password is wrong, so only its refusal deletes it.
///
/// A delete that refusal asks for goes to the store here, as the form comes
/// back, not with the form's next frame: the window can be closed before
/// there is one.
fn back_on_the_form(
    login: &mut Login,
    ended: LoginEnd,
    vault: &remember::Vault,
) -> remember::Recall {
    login.came_back(
        ended.refused == Some(oss_proto::s2c::login_code::BAD_PASSWORD),
        !ended.redirected,
    );
    hand_deletes_to_the_store(login, None, vault);
    remember::Recall::default()
}

/// Enter held back for a moment after a screen of the login changes: the
/// form coming back after a refusal, a box appearing over the connecting
/// screen. An Enter pressed for the screen before -- or still held from it --
/// must not answer the new one: it would send the same login again, or say
/// yes to a question not yet read.
#[derive(Debug, Clone, Copy, Default)]
struct EnterGuard {
    /// Enter is held back until then.
    until: Option<std::time::Instant>,
    /// Enter was down when the screen changed: held back until it comes up.
    wait_release: bool,
}

impl EnterGuard {
    const FOR: std::time::Duration = crate::game::ANSWER_WAIT;

    fn new(now: std::time::Instant, enter_held: bool) -> Self {
        Self {
            until: Some(now + Self::FOR),
            wait_release: enter_held,
        }
    }

    /// Whether the moment after the change is still running. A click on
    /// Play is held back for it as Enter is -- the second click of a
    /// double-click lands on the form the first one's refusal brought back
    /// -- but not for a held Enter, which a click has nothing to do with.
    fn holds(&self, now: std::time::Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    /// This frame's strokes, without Enter while it is held back.
    fn filter(
        &mut self,
        strokes: &[Stroke],
        enter_held: bool,
        now: std::time::Instant,
    ) -> Vec<Stroke> {
        if self.wait_release && !enter_held {
            self.wait_release = false;
        }
        let active = self.wait_release || self.until.is_some_and(|until| now < until);
        if !active {
            self.until = None;
            return strokes.to_vec();
        }
        strokes
            .iter()
            .filter(|s| !matches!(s.key, Some(KeyCode::Enter | KeyCode::NumpadEnter)))
            .copied()
            .collect()
    }
}

/// Whether Enter is down now.
fn enter_held(input: &InputState) -> bool {
    input.held(KeyCode::Enter) || input.held(KeyCode::NumpadEnter)
}

/// The log line for a scripted key: the key, except into the password box,
/// whose keys would spell the password.
fn pressed_line(key: KeyCode, into_password: bool) -> String {
    if into_password {
        "--press: a key into the password box".into()
    } else {
        format!("--press: {key:?}")
    }
}

/// The zone let the login made from `login` in, with the code `admitted`,
/// and shows the player under the name `shown`: an account closed by a
/// wrong-password refusal is open to the store again, and the password is
/// kept if Remember is ticked and the zone checked it -- now, and only now. A
/// box the player cleared opens to the store again only once that save is
/// done ([`Login::reopens_when_saved`]): with nothing saved, the saved
/// password the player cleared could be offered again, though nothing
/// proved it right.
fn entered(
    login: &mut Login,
    store: Option<&Arc<dyn oss_credstore::PasswordStore>>,
    admitted: Option<u8>,
    shown: Option<&str>,
) -> Option<std::sync::mpsc::Receiver<()>> {
    login.accepted();
    // The deletes owed from before go ahead of the save: a save they came
    // after would be deleted by them.
    if let Some(store) = store {
        remember::retry_owed(login, None, store);
    }
    match store {
        Some(store) if password_was_checked(admitted, shown) => {
            // Once the store has saved it, what is in the box is the saved
            // password, and the form marks it so when it next reads the
            // store's news ([`remember::read_news`]). Until then a refusal
            // of it deletes the saved one only if it is the same.
            let saving = remember::settle(store, login);
            if saving.is_some() {
                login.reopens_when_saved = login.account();
                login.labels_when_saved = login.account();
            }
            saving
        }
        _ => None,
    }
}

/// Whether the zone checked the password when it let the login in, from the
/// code it let it in with and the name it shows the player under.
///
/// Two admits check nothing, so a mistyped password gets in by them -- and
/// must not be saved over a good one:
/// - "no scores kept" (0x0D), a zone whose billing server is down;
/// - ASSS with its billing server down, the name not in its password cache:
///   it admits with 0x00, unauthenticated, and puts `^` in front of the name
///   (`billing_ssc.c`, `pwcache_done`, `NOT_FOUND`). A name typed on the form
///   cannot begin with `^`, so one shown that way is the zone's doing.
fn password_was_checked(admitted: Option<u8>, shown: Option<&str>) -> bool {
    admitted != Some(oss_proto::s2c::login_code::NO_SCORES)
        && !shown.is_some_and(|name| name.starts_with('^'))
}

/// Keeps `modifiers` as the window reports them.
fn note_modifiers(modifiers: &mut winit::keyboard::ModifiersState, event: &WindowEvent) {
    if let WindowEvent::ModifiersChanged(m) = event {
        *modifiers = m.state();
    }
}

/// The text a key typed, as the screen showing receives it.
///
/// On the start-up form and the connecting screen's boxes a shortcut types
/// nothing ([`key_text`]), judged by the modifiers the window reports: they
/// are refreshed when the window gains focus, and on Windows they leave out the
/// Ctrl made up for AltGr, which the client's own table of held keys can keep
/// as held long after. Everywhere else -- the game, its chat above all -- the
/// text goes through exactly as the window sent it: holding Alt for the big
/// radar while typing a line still types.
fn typed_text(text: &str, modifiers: winit::keyboard::ModifiersState, on_a_form: bool) -> &str {
    if !on_a_form {
        return text;
    }
    key_text(
        text,
        modifiers.control_key(),
        modifiers.alt_key(),
        modifiers.super_key(),
    )
}

/// The text a key typed, or none for a shortcut.
///
/// The window reports the plain letter for a shortcut: Ctrl+V on Linux, Ctrl+V
/// or Command+V on a Mac, and Alt with a letter on Windows and Linux, arrive
/// as the letter. A shortcut is not typing, and a "v" put into the password
/// box would replace or add to the password. So no text while Ctrl or the logo
/// key is held, nor while Alt is held on Windows and Linux.
///
/// Except where the modifier is how a character is typed: Windows reports
/// AltGr as Ctrl and Alt together, and AltGr types (the euro sign, and much
/// else on many layouts); a Mac's Option, which it reports as Alt, types too.
/// Linux's AltGr is not reported as Alt, so it types whatever this says.
fn key_text(text: &str, ctrl: bool, alt: bool, logo: bool) -> &str {
    let altgr = cfg!(windows) && ctrl && alt;
    let option = cfg!(target_os = "macos") && alt && !ctrl;
    if logo || (ctrl && !altgr) || (alt && !altgr && !option) {
        ""
    } else {
        text
    }
}

/// `known_servers.txt` beside the settings file, for OpenSec keys.
fn known_servers_path(o: &Options) -> Option<PathBuf> {
    o.settings_path
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|d| d.join("known_servers.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test run's `--directory 127.0.0.1:4991` reached a real settings
    /// file, twice, and the next ordinary start showed a local
    /// directory and no zones. The command line is for this run; the settings
    /// screen, and so its Save, starts from what the file said.
    ///
    /// This fails on the version before the fix, which built the screen's
    /// starting values from the merged options.
    #[test]
    fn the_command_line_is_never_saved_into_the_settings_file() {
        let dir = std::env::temp_dir().join(format!("oss-client-b108-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let file = dir.join("settings.ini");
        std::fs::write(
            &file,
            "[directory]
servers = dir.example:4990
[video]
scale = 3
",
        )
        .expect("written");
        let args = [
            "--config",
            file.to_str().expect("a path"),
            "--directory",
            "127.0.0.1:4991",
            "--scale",
            "1",
            "--mute",
        ];
        let o = crate::cli::options(args.iter().map(|s| s.to_string()))
            .expect("parsed")
            .expect("not --help");
        std::fs::remove_dir_all(&dir).ok();

        // This run does what the command line asked.
        assert!(o.directories.iter().any(|d| d == "127.0.0.1:4991"));
        assert_eq!(o.scale, Some(1.0));
        assert!(o.mute);
        // What a Save would write is the file's own, untouched.
        let saved = current_config(&o).to_text(&o.supplied.mechanisms);
        assert!(!saved.contains("127.0.0.1"), "{saved}");
        assert!(saved.contains("servers = dir.example:4990"), "{saved}");
        assert!(saved.contains("scale = 3"), "{saved}");
        assert!(saved.contains("mute = false"), "{saved}");
    }

    /// A settings file naming a mechanism this build does not have keeps the
    /// word across a Save. It used to be read against a fixed list, dropped as
    /// unknown, and written back as `auto`, so saving any setting -- the
    /// volume, say -- quietly undid the player's choice. A build that does have
    /// the mechanism reads the same file and uses it.
    #[test]
    fn a_mechanism_named_in_the_settings_file_survives_a_save() {
        use oss_session::security::{Era, SecurityMode};

        let dir = std::env::temp_dir().join(format!("oss-client-keepword-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let file = dir.join("settings.ini");
        std::fs::write(
            &file,
            "[network]\nsecurity = dummy@example.org\n[audio]\nvolume = 40\n",
        )
        .expect("written");
        let args = || ["--config", file.to_str().expect("a path")].map(String::from);

        // A build without it: auto for this run, and the word kept.
        let o = crate::cli::options(args().into_iter())
            .expect("parsed")
            .expect("not --help");
        assert_eq!(o.security, SecurityMode::Auto);
        let mut cfg = current_config(&o);
        cfg.volume = 70;
        let saved = cfg.to_text(&o.supplied.mechanisms);
        assert!(saved.contains("security = dummy@example.org"), "{saved}");
        assert!(saved.contains("volume = 70"), "{saved}");
        std::fs::write(&file, &saved).expect("saved");

        // A build that registers it, reading the saved file: it is used.
        let mut supplied = Supplied::default();
        supplied
            .mechanisms
            .register(oss_session::test_zone::dummy_mechanism(
                "dummy@example.org",
                "Dummy",
                Era::Modern,
                2000,
            ))
            .unwrap();
        let o = crate::cli::options_with(args().into_iter(), supplied)
            .expect("parsed")
            .expect("not --help");
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(o.security.name(), "dummy@example.org");
        let saved = current_config(&o).to_text(&o.supplied.mechanisms);
        assert!(saved.contains("security = dummy@example.org"), "{saved}");
        assert!(
            saved.contains("; Or name one to use it alone: none, vie, dummy@example.org, opensec."),
            "{saved}"
        );
    }

    /// The client's start-up lines, exactly, for this repository's own build,
    /// and for one that registers a mechanism of middle strength.
    #[test]
    fn the_start_up_lines_are_exact() {
        let o = crate::cli::options(["--sandbox"].map(String::from).into_iter())
            .expect("parsed")
            .expect("not --help");
        assert_eq!(
            startup_lines(&o),
            [
                "Mechanisms supported: None, Subspace, OpenSecurity",
                "Automatic order: OpenSecurity, then Subspace",
            ]
        );

        let mut supplied = Supplied::default();
        supplied
            .mechanisms
            .register(oss_session::test_zone::dummy_mechanism(
                "dummy@example.org",
                "Dummy",
                oss_session::security::Era::Modern,
                2000,
            ))
            .unwrap();
        let o = crate::cli::options_with(["--sandbox"].map(String::from).into_iter(), supplied)
            .expect("parsed")
            .expect("not --help");
        assert_eq!(
            startup_lines(&o),
            [
                "Mechanisms supported: None, Subspace, Dummy, OpenSecurity",
                "Automatic order: OpenSecurity, then Dummy, then Subspace",
            ]
        );
    }

    /// "The scale number doesn't seem to stick or even take effect" -- the
    /// second half of that was choosing 0, which resolved to nothing at all.
    #[test]
    fn zero_means_the_display_rather_than_no_change() {
        // "From display" reaches here as `None`, and must come back as a real
        // scale. Returning the old one is what made the setting look dead.
        assert_eq!(wanted_scale(None, 1.0), 1.0, "an ordinary display");
        assert_eq!(wanted_scale(None, 2.0), 2.0, "a high-DPI one");
        assert_eq!(
            wanted_scale(None, 1.5),
            1.5,
            "150% is 1.5, not rounded to 2"
        );
        assert_eq!(wanted_scale(None, 1.25), 1.25);
        assert_eq!(wanted_scale(None, 1.1), 1.0, "to the nearest quarter");
        assert_eq!(
            wanted_scale(None, 0.0),
            1.0,
            "never zero, whatever is asked"
        );
        // A chosen scale is kept, and kept inside what the renderer accepts.
        assert_eq!(wanted_scale(Some(3.0), 1.0), 3.0);
        assert_eq!(wanted_scale(Some(1.75), 2.0), 1.75);
        assert_eq!(wanted_scale(Some(99.0), 1.0), 8.0);
        assert_eq!(
            wanted_scale(Some(0.0), 2.0),
            1.0,
            "0 as a value, not as None"
        );
    }

    /// The zone is told the view in game pixels, which at a middle scale is
    /// the window over a fraction.
    #[test]
    fn the_view_the_zone_is_told_follows_a_middle_scale() {
        assert_eq!(view_size(1920, 1080, 1.0), (1920, 1080));
        assert_eq!(view_size(1920, 1080, 1.5), (1280, 720));
        assert_eq!(view_size(5120, 1440, 1.25), (4096, 1152));
    }

    /// The zone's name between "Open SubSpace" and the address when the zone
    /// list has it; the address alone when it does not; and after a redirect,
    /// the new address looked up afresh.
    #[test]
    fn the_title_names_the_zone_when_the_list_does() {
        let names = vec![
            ("127.0.0.1:5000".to_string(), "Home Zone".to_string()),
            ("127.0.0.1:6000".to_string(), " ".to_string()),
        ];
        assert_eq!(
            window_title("127.0.0.1:5000", &names),
            "Open SubSpace — Home Zone — 127.0.0.1:5000"
        );
        assert_eq!(
            window_title("10.0.0.9:5000", &names),
            "Open SubSpace — 10.0.0.9:5000",
            "typed by hand, or a redirect to an address the list does not hold"
        );
        assert_eq!(
            window_title("127.0.0.1:6000", &names),
            "Open SubSpace — 127.0.0.1:6000",
            "a blank name is no name"
        );
        assert_eq!(
            window_title("127.0.0.1:5000", &[]),
            "Open SubSpace — 127.0.0.1:5000",
            "straight in with --server: no list"
        );
    }

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "1970-01-01-000000");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29-000000");
        assert_eq!(utc_stamp(1_798_765_432), "2027-01-01-010352");
    }

    #[test]
    fn ping_is_banded_by_quality() {
        use crate::game::view::color;
        // Unanswered is dimmed, not red: it is not a bad ping, it is no ping.
        assert_eq!(super::ping_color(None), color::DARK_RED);
        assert_eq!(super::ping_color(Some(0)), color::GREEN);
        // The zones measured against live servers sit around here.
        assert_eq!(super::ping_color(Some(72)), color::GREEN);
        assert_eq!(super::ping_color(Some(115)), color::YELLOW);
        // Band edges land on the better side.
        assert_eq!(super::ping_color(Some(100)), color::GREEN);
        assert_eq!(super::ping_color(Some(101)), color::YELLOW);
        assert_eq!(super::ping_color(Some(250)), color::YELLOW);
        assert_eq!(super::ping_color(Some(251)), color::RED);
    }
}

/// The start-up screen with a saved password, driven frame by frame through
/// [`form_frame`] with keystrokes shaped as the window delivers them.
#[cfg(test)]
mod saved_password_on_the_form {
    use super::*;
    use crate::game::login::Field;
    use crate::game::remember::{HOLD_LIMIT, Recall, Vault, settle};
    use oss_credstore::{MemoryStore, PasswordStore, StoreError, account};
    use oss_session::directory::ZoneInfo;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    const A: &str = "zone-a.example:5000";
    const B: &str = "zone-b.example:5000";
    const SAVED: &str = "Invented12";
    /// The zone's refusal of a wrong password.
    const WRONG: Option<u8> = Some(oss_proto::s2c::login_code::BAD_PASSWORD);

    /// A store whose answers wait until the test lets them go, so the answer
    /// can be made to arrive in a chosen frame. Saving does not wait, nor
    /// does forgetting unless `forgets_wait`. A test that never opens it is
    /// let go after twenty seconds.
    #[derive(Default)]
    struct Gated {
        inner: MemoryStore,
        open: Mutex<bool>,
        opened: Condvar,
        forgets_wait: bool,
        /// Raised once a delete has begun, before it waits at the gate.
        forgetting: std::sync::atomic::AtomicBool,
    }

    impl Gated {
        fn open(&self) {
            *self.open.lock().expect("gate") = true;
            self.opened.notify_all();
        }

        fn shut(&self) {
            *self.open.lock().expect("gate") = false;
        }

        /// Waits for a delete to be under way: asked for is not yet begun,
        /// and on a busy machine the store's thread can be some way behind.
        fn forget_under_way(&self) {
            let until = Instant::now() + Duration::from_secs(20);
            while !self.forgetting.load(std::sync::atomic::Ordering::SeqCst) {
                assert!(Instant::now() < until, "no delete was ever begun");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn wait(&self) {
            let open = self.open.lock().expect("gate");
            let _ = self
                .opened
                .wait_timeout_while(open, Duration::from_secs(20), |open| !*open)
                .expect("gate");
        }
    }

    /// Opens a gated store when the test ends, passing or failing: the store's
    /// one thread serves every test, and a gate left shut would hold up the rest.
    struct OpensOnDrop(Arc<Gated>);

    impl Drop for OpensOnDrop {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    impl PasswordStore for Gated {
        fn accounts(&self) -> Result<Vec<String>, StoreError> {
            self.inner.accounts()
        }
        fn save(&self, who: &str, password: &str) -> Result<(), StoreError> {
            self.inner.save(who, password)
        }
        fn load(&self, who: &str) -> Result<Option<String>, StoreError> {
            self.wait();
            self.inner.load(who)
        }
        fn forget(&self, who: &str) -> Result<(), StoreError> {
            self.forgetting
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if self.forgets_wait {
                self.wait();
            }
            self.inner.forget(who)
        }
    }

    fn zone(name: &str, address: &str) -> ZoneInfo {
        ZoneInfo {
            name: name.into(),
            description: String::new(),
            address: address.into(),
            players: 0,
            ping_ms: None,
        }
    }

    /// A key typing `c`, as the window delivers it.
    fn key(c: char) -> Stroke {
        const LETTERS: [KeyCode; 26] = [
            KeyCode::KeyA,
            KeyCode::KeyB,
            KeyCode::KeyC,
            KeyCode::KeyD,
            KeyCode::KeyE,
            KeyCode::KeyF,
            KeyCode::KeyG,
            KeyCode::KeyH,
            KeyCode::KeyI,
            KeyCode::KeyJ,
            KeyCode::KeyK,
            KeyCode::KeyL,
            KeyCode::KeyM,
            KeyCode::KeyN,
            KeyCode::KeyO,
            KeyCode::KeyP,
            KeyCode::KeyQ,
            KeyCode::KeyR,
            KeyCode::KeyS,
            KeyCode::KeyT,
            KeyCode::KeyU,
            KeyCode::KeyV,
            KeyCode::KeyW,
            KeyCode::KeyX,
            KeyCode::KeyY,
            KeyCode::KeyZ,
        ];
        const DIGITS: [KeyCode; 10] = [
            KeyCode::Digit0,
            KeyCode::Digit1,
            KeyCode::Digit2,
            KeyCode::Digit3,
            KeyCode::Digit4,
            KeyCode::Digit5,
            KeyCode::Digit6,
            KeyCode::Digit7,
            KeyCode::Digit8,
            KeyCode::Digit9,
        ];
        let code = match c.to_ascii_lowercase() {
            l @ 'a'..='z' => LETTERS[usize::from(l as u8 - b'a')],
            d @ '0'..='9' => DIGITS[usize::from(d as u8 - b'0')],
            _ => return Stroke::text(c),
        };
        Stroke::press(code).typing(c)
    }

    fn backspace() -> Stroke {
        Stroke::press(KeyCode::Backspace).typing('\u{8}')
    }

    fn enter() -> Stroke {
        Stroke::press(KeyCode::Enter).typing('\r')
    }

    fn tab() -> Stroke {
        Stroke::press(KeyCode::Tab).typing('\t')
    }

    /// The start-up screen: name and zone A remembered, the cursor on the
    /// password, zones A and B in the list, a password store.
    struct Form {
        login: Login,
        recall: Recall,
        browser: crate::game::zones::ZoneBrowser,
        hold: Option<remember::Hold>,
        /// The zone rows as the last frame drew them; `None` draws the list
        /// as it is now, every frame.
        drawn: Option<Vec<(usize, String)>>,
        vault: Vault,
        now: Instant,
        guard: EnterGuard,
    }

    impl Form {
        fn new(store: Arc<dyn PasswordStore>) -> Self {
            let mut login = Login::default();
            login.name = "Pilot".into();
            login.server = A.into();
            login.set_vault(true);
            login.focus_on(Field::Password);
            let mut browser = crate::game::zones::ZoneBrowser::open(&[]);
            browser.zones = vec![zone("A", A), zone("B", B)];
            Self {
                login,
                recall: Recall::default(),
                browser,
                hold: None,
                drawn: None,
                vault: Vault::ready(store),
                now: Instant::now(),
                guard: EnterGuard::default(),
            }
        }

        /// A store holding `SAVED` for Pilot: one password, offered for
        /// zone A and zone B alike.
        fn with_saved() -> (Self, Arc<MemoryStore>) {
            let mem = Arc::new(MemoryStore::default());
            mem.save(&account("Pilot").expect("a name"), SAVED)
                .expect("saved");
            (Self::new(mem.clone()), mem)
        }

        /// One frame, 16 ms of the screen's time.
        fn frame(&mut self, strokes: &[Stroke]) -> Option<Choice> {
            self.frame_with(strokes, None)
        }

        /// One frame with a click on `spot`, and any keys that came with it.
        fn click(&mut self, spot: Spot, strokes: &[Stroke]) -> Option<Choice> {
            self.frame_with(strokes, Some(spot))
        }

        fn frame_with(&mut self, strokes: &[Stroke], pointed: Option<Spot>) -> Option<Choice> {
            self.now += Duration::from_millis(16);
            let drawn = self.drawn.clone().unwrap_or_else(|| {
                (self.browser.zones.iter().enumerate())
                    .map(|(i, z)| (i, z.address.clone()))
                    .collect()
            });
            form_frame(
                FormParts {
                    login: &mut self.login,
                    recall: &mut self.recall,
                    browser: &mut self.browser,
                    hold: &mut self.hold,
                    guard: &mut self.guard,
                },
                &self.vault,
                FormInput {
                    strokes,
                    shift: false,
                    clicked: pointed.is_some(),
                    pointed,
                    drawn_zones: &drawn,
                    enter_held: false,
                    now: self.now,
                },
            )
        }

        /// Frames with no keys, each with a moment for the store's thread.
        fn wait_frames(&mut self, n: usize) {
            for _ in 0..n {
                assert!(self.frame_and_wait(&[]).is_none(), "nothing was pressed");
            }
        }

        /// A frame, then a moment for the store's thread, which answers on
        /// its own time and not the screen's.
        fn frame_and_wait(&mut self, strokes: &[Stroke]) -> Option<Choice> {
            let choice = self.frame(strokes);
            std::thread::sleep(Duration::from_millis(2));
            choice
        }

        /// Frames with no keys for `ms` of the screen's time.
        fn idle(&mut self, ms: u64) {
            for _ in 0..ms / 16 {
                assert!(self.frame(&[]).is_none(), "nothing was pressed");
            }
        }

        /// Frames with no keys until the store has answered and `done` holds.
        fn until(&mut self, done: fn(&Login) -> bool) {
            let start = Instant::now();
            while (!done(&self.login) || self.recall.looking())
                && start.elapsed() < Duration::from_secs(5)
            {
                self.frame_and_wait(&[]);
            }
            assert!(done(&self.login), "waited five seconds");
        }

        /// Until the store has put Pilot's saved password in the box.
        fn filled(&mut self) {
            self.until(|l| l.recalled.is_some());
            assert_eq!(self.login.password, SAVED);
        }

        /// Types `text`, a key a frame.
        fn type_text(&mut self, text: &str) {
            for c in text.chars() {
                assert!(self.frame(&[key(c)]).is_none());
            }
        }

        /// Backspace held down: the press, then the window repeating it.
        fn hold_backspace(&mut self, frames: usize) {
            self.frame(&[backspace()]);
            for _ in 1..frames {
                self.frame(&[backspace().repeated(true)]);
            }
        }

        /// Walks the zone list down to zone B.
        fn walk_to_zone_b(&mut self) {
            self.login.focus_zones();
            self.frame(&[Stroke::press(KeyCode::ArrowDown)]);
            assert_eq!(self.login.server, B);
        }

        /// What a Play from these strokes sends: the zone and the password,
        /// once anything it waited for has come.
        fn play(&mut self, strokes: &[Stroke]) -> (String, String) {
            let o = self.connect_with(strokes);
            (o.server, o.password)
        }

        /// The connection a Play from these strokes asks for, once anything
        /// it waited for has come.
        fn connect_with(&mut self, strokes: &[Stroke]) -> ServerOptions {
            let mut choice = self.frame(strokes);
            let start = Instant::now();
            while choice.is_none() && start.elapsed() < Duration::from_secs(5) {
                choice = self.frame_and_wait(&[]);
            }
            match choice {
                Some(Choice::Connect(o)) => *o,
                _ => panic!("Play should connect"),
            }
        }

        /// The form back after that login, as the app rebuilds it.
        /// `refused`: the code the zone refused the login with, or none when
        /// it did not refuse it (a timeout, a cancel, back from the game).
        ///
        /// As the app does, Enter is held back for a moment after the form
        /// comes back; this waits that moment out, as a player reading the
        /// form does. [`Form::back_at_once`] does not.
        fn back(&mut self, refused: Option<u8>) {
            self.back_at_once(refused);
            self.idle(520);
        }

        /// The form back after a login, and nothing waited for.
        fn back_at_once(&mut self, refused: Option<u8>) {
            self.recall = back_on_the_form(
                &mut self.login,
                LoginEnd {
                    refused,
                    redirected: false,
                },
                &self.vault,
            );
            self.hold = None;
            self.guard = EnterGuard::new(self.now, false);
        }
    }

    /// A password typed over the saved one belongs to the player: picking
    /// another zone does not take it out, and Play sends it.
    #[test]
    fn a_typed_password_stays_when_the_zone_changes() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("abc");
        f.walk_to_zone_b();
        assert_eq!(f.login.password, "abc");
        f.idle(1000);
        assert_eq!(f.login.password, "abc", "and the store does not fill it");
        assert_eq!(f.play(&[enter()]), (B.into(), "abc".into()));
    }

    /// Walking to another zone and pressing Enter in one frame, which also
    /// runs the second look at Play: the typed password goes, never an empty
    /// one; and an untouched saved one, taken out with zone A, is the name's
    /// one saved password, put back in for zone B.
    #[test]
    fn enter_on_another_zone_in_the_same_frame() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("abc");
        f.login.focus_zones();
        let walk_and_play = [Stroke::press(KeyCode::ArrowDown), enter()];
        assert_eq!(f.play(&walk_and_play), (B.into(), "abc".into()));

        let (mut f, _) = Form::with_saved();
        f.filled();
        f.login.focus_zones();
        assert_eq!(
            f.play(&walk_and_play),
            (B.into(), SAVED.into()),
            "the name's one saved password, at zone B too"
        );
    }

    /// The saved password is the name's, for every zone. Sent untouched and
    /// back after a login that proved nothing about it, another zone picked
    /// offers it again. Refused as wrong, it is deleted, and no other zone is
    /// offered it: a wrong saved password costs one try, at one zone.
    #[test]
    fn a_saved_password_goes_to_another_zone_only_until_one_refuses_it() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(None);
        assert_eq!(f.login.password, SAVED, "back with what was sent");
        f.walk_to_zone_b();
        f.frame(&[]);
        f.until(|l| l.recalled.is_some());
        assert_eq!(f.login.password_source(), "saved, untouched");
        assert_eq!(f.play(&[enter()]), (B.into(), SAVED.into()));

        f.back(WRONG);
        assert!(f.login.password.is_empty(), "a wrong password goes");
        f.frame(&[]);
        assert!(
            gone_from(&mem, &account("Pilot").expect("a name")),
            "deleted"
        );
        f.login.focus_zones();
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        assert_eq!(f.login.server, A);
        f.idle(2000);
        f.wait_frames(20);
        assert!(f.login.password.is_empty(), "not offered at zone A");
        assert!(f.frame(&[enter()]).is_none(), "and Enter sends nothing");
    }

    /// A login made with a password typed before the store had answered, that
    /// timed out: the box is the player's, and cleared it stays empty, the
    /// zone picked again included. And a store that answered only after Play
    /// gave up waiting for it fills a box no key has gone into.
    #[test]
    fn the_saved_password_is_offered_when_the_store_had_not_answered() {
        let (mut f, _) = Form::with_saved();
        f.type_text("wrong");
        assert_eq!(f.play(&[enter()]), (A.into(), "wrong".into()));
        // Timed out: says nothing about the password. (Refused as wrong, the
        // saved password is not offered in its place.)
        f.back(None);
        f.hold_backspace(8);
        f.idle(2000);
        f.wait_frames(20);
        assert!(f.login.password.is_empty(), "cleared, it stays so");
        assert_eq!(f.recall.answer_for(&f.login), Some(false));
        f.walk_to_zone_b();
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        stays_cleared(&mut f, "the zone picked again");

        let gated = Arc::new(Gated::default());
        let _opens = OpensOnDrop(gated.clone());
        gated
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(gated.clone());
        f.idle(600);
        assert!(f.recall.looking(), "asked, and no answer yet");
        assert!(f.frame(&[enter()]).is_none(), "Play waits for the store");
        f.idle(HOLD_LIMIT.as_millis() as u64 - 100);
        f.wait_frames(20);
        assert!(f.hold.is_none(), "gave up waiting, and sent nothing");
        assert_eq!(
            f.login.error.as_deref(),
            Some("Couldn't read your saved password; type it")
        );
        gated.open();
        f.filled();
        assert_eq!(f.recall.answer_for(&f.login), Some(true));
    }

    /// The saved password sent untouched and refused: the first key
    /// replaces it, one Backspace empties the box, and it stays empty.
    #[test]
    fn a_refused_saved_password_is_not_offered_again() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        f.type_text("x");
        assert_eq!(f.login.password, "x");

        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        f.frame(&[backspace()]);
        assert!(f.login.password.is_empty(), "one Backspace empties it");
        f.idle(2000);
        assert!(f.login.password.is_empty(), "and it stays empty");
        assert_eq!(f.recall.answer_for(&f.login), Some(false));
    }

    /// The saved password sent untouched and refused as wrong is deleted from
    /// the store: the zone has just proved it wrong. One the player typed over
    /// is not touched: the saved one was never tried.
    #[test]
    fn a_saved_password_refused_as_wrong_is_deleted_only_if_it_was_sent() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        f.frame(&[]);
        let start = Instant::now();
        while mem
            .load(&account("Pilot").expect("a name"))
            .expect("read")
            .is_some()
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            None,
            "deleted"
        );

        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.type_text("Typed1");
        assert_eq!(f.play(&[enter()]), (A.into(), "Typed1".into()));
        f.back(WRONG);
        f.wait_frames(30);
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "typed over: the saved one stays"
        );

        // Back from a timeout with it untouched, then refused as wrong on the
        // next try: still the saved password, still deleted.
        let (mut f, mem) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(None);
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        f.frame(&[]);
        let start = Instant::now();
        while mem
            .load(&account("Pilot").expect("a name"))
            .expect("read")
            .is_some()
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            None
        );
    }

    /// The password box stops at 31 characters, all the original client
    /// sends; and a character with no Windows-1252 byte, in the password or
    /// the name, is refused on the form, never sent.
    #[test]
    fn the_password_box_holds_what_a_zone_can_receive() {
        let mem = Arc::new(MemoryStore::default());
        let mut f = Form::new(mem.clone());
        f.idle(1000);
        f.type_text(&"a".repeat(40));
        assert_eq!(f.login.password.chars().count(), 31, "stops at 31");

        let mut f = Form::new(mem.clone());
        f.idle(1000);
        f.type_text("pw\u{142}");
        assert!(f.frame(&[enter()]).is_none(), "not sent");
        assert!(
            f.login
                .error
                .as_deref()
                .is_some_and(|e| e.contains("password") && !e.contains('\u{142}')),
            "{:?}",
            f.login.error
        );
        assert_eq!(f.login.focused(), Field::Password);

        let mut f = Form::new(mem);
        f.login.name = "\u{418}\u{432}\u{430}\u{43d}".into();
        f.idle(1000);
        f.type_text("pw");
        assert!(f.frame(&[enter()]).is_none(), "not sent");
        assert_eq!(f.login.focused(), Field::Name);
    }

    /// Let in unchecked, the password is not saved: with "no scores kept"
    /// (0x0D), or -- ASSS with its billing server down, the name not in its
    /// cache -- with 0x00 and the name shown back with a `^` in front. Let in
    /// with anything else, it is.
    #[test]
    fn a_login_let_in_unchecked_is_not_saved() {
        use oss_proto::s2c::login_code;
        assert!(!password_was_checked(
            Some(login_code::NO_SCORES),
            Some("Pilot")
        ));
        assert!(!password_was_checked(Some(login_code::OK), Some("^Pilot")));
        assert!(password_was_checked(Some(login_code::OK), Some("Pilot")));
        assert!(password_was_checked(Some(login_code::OK), None));
        assert!(password_was_checked(
            Some(login_code::SPEC_ONLY),
            Some("Pilot")
        ));
    }

    /// A login made with the saved password that timed out, was cancelled,
    /// lost its connection, or was refused for any reason but a wrong password
    /// -- a lock-out included -- proves nothing about the password: the box
    /// comes back with it, and, left untouched, the zone picked again offers
    /// it again. Only a wrong-password refusal closes it.
    #[test]
    fn only_a_wrong_password_stops_the_saved_one_being_offered() {
        use oss_proto::s2c::login_code;
        for refused in [
            None,
            Some(login_code::SERVER_BUSY),
            Some(login_code::LOCKED),
            Some(login_code::FULL),
        ] {
            let (mut f, _) = Form::with_saved();
            f.filled();
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
            f.back(refused);
            assert_eq!(f.login.password, SAVED, "refused: {refused:?}");
            f.walk_to_zone_b();
            f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
            f.frame(&[]);
            f.until(|l| !l.password.is_empty());
            assert_eq!(f.login.password, SAVED, "refused: {refused:?}");
        }

        // A wrong-password refusal does: the box comes back empty, and the
        // zone picked again does not offer it.
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(Some(login_code::BAD_PASSWORD));
        assert!(f.login.password.is_empty());
        f.walk_to_zone_b();
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        f.idle(2000);
        f.wait_frames(20);
        assert!(f.login.password.is_empty(), "not offered again");
    }

    /// Play with no password in the box, whatever emptied it, stays on the
    /// form and says why: frames go by and nothing is sent.
    fn sends_nothing(f: &mut Form) {
        f.wait_frames(60);
        assert!(f.hold.is_none(), "no Play left waiting");
        assert_eq!(f.login.focused(), Field::Password, "the box is waiting");
        assert!(f.login.error.is_some(), "and the form says why");
    }

    /// The password that came back with the form for zone A, typed, in the
    /// box: walking to zone B and pressing Enter in one frame takes it out,
    /// the saved one is not put in its place, and the empty box is not sent.
    #[test]
    fn a_returned_password_leaving_with_its_zone_sends_no_empty_one() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("TypedForA");
        assert_eq!(f.play(&[enter()]), (A.into(), "TypedForA".into()));
        f.back(None);
        f.login.focus_zones();
        let walk_and_play = [Stroke::press(KeyCode::ArrowDown), enter()];
        assert!(f.frame(&walk_and_play).is_none());
        sends_nothing(&mut f);
        assert_eq!(f.login.error.as_deref(), Some("Enter your password"));
    }

    /// The same by clicks: a zone row, then Play.
    #[test]
    fn clicking_a_zone_away_from_a_returned_password_then_play_sends_nothing() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("TypedForA");
        assert_eq!(f.play(&[enter()]), (A.into(), "TypedForA".into()));
        f.back(None);
        assert!(f.click(Spot::Zone(1), &[]).is_none());
        assert!(f.click(Spot::Play, &[]).is_none());
        sends_nothing(&mut f);
    }

    /// The password that came back with the form after a login -- refused as
    /// wrong, or timed out -- is never added to: typing sends what was typed.
    #[test]
    fn a_returned_password_is_replaced_not_added_to() {
        for refused in [WRONG, None] {
            let mem = Arc::new(MemoryStore::default());
            let mut f = Form::new(mem);
            f.idle(1000);
            f.type_text("wrong1");
            assert_eq!(f.play(&[enter()]), (A.into(), "wrong1".into()));
            f.back(refused);
            f.idle(1000);
            f.type_text("right1");
            assert_eq!(
                f.play(&[enter()]),
                (A.into(), "right1".into()),
                "{refused:?}"
            );
        }
    }

    /// A typed password that came back with the form does not follow it to
    /// another zone or another name: it leaves. The name's saved password is
    /// not put in its place, since the player typed for that name; another
    /// name with nothing saved gets nothing either.
    #[test]
    fn a_returned_password_stays_with_its_own_name_and_zone() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("TypedForA");
        assert_eq!(f.play(&[enter()]), (A.into(), "TypedForA".into()));
        f.back(None);
        f.walk_to_zone_b();
        f.frame(&[]);
        f.idle(1000);
        assert!(f.login.password.is_empty(), "left with zone A");
        assert!(f.frame(&[enter()]).is_none());
        sends_nothing(&mut f);
        f.login.focus_on(Field::Password);
        f.type_text("TypedForB");
        assert_eq!(f.play(&[enter()]), (B.into(), "TypedForB".into()));
        f.back(None);
        f.login.name = "Someone".into();
        f.idle(1000);
        assert!(f.login.password.is_empty(), "nothing saved for this name");
        assert!(f.frame(&[enter()]).is_none());
        sends_nothing(&mut f);
    }

    /// Left and Right on the Remember line do nothing to it: only Space, or a
    /// click on its box or label, unticks, and unticking deletes.
    #[test]
    fn only_space_unticks_remember() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        // Well after the store ticked it: an untick meant as one.
        f.idle(800);
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::ArrowLeft)]);
        f.frame(&[Stroke::press(KeyCode::ArrowRight)]);
        f.wait_frames(20);
        assert!(f.login.remember, "still ticked");
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "still saved"
        );
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(!f.login.remember, "Space unticks");
    }

    /// Enter on the zone list plays the Zone field: a zone typed there by hand
    /// is played, whether the list was never moved, or was walked first and
    /// the field typed over afterwards.
    #[test]
    fn enter_on_the_list_plays_the_zone_field() {
        let mem = Arc::new(MemoryStore::default());
        let mut f = Form::new(mem.clone());
        f.login.server = B.into();
        f.idle(1000);
        f.type_text("pwForB");
        f.login.focus_zones();
        assert_eq!(
            f.play(&[enter()]),
            (B.into(), "pwForB".into()),
            "never moved"
        );

        let mut f = Form::new(mem);
        f.idle(1000);
        f.type_text("pwForC");
        f.walk_to_zone_b();
        f.login.server = "zone-c.example:5000".into();
        f.login.focus_zones();
        assert_eq!(
            f.play(&[enter()]),
            ("zone-c.example:5000".into(), "pwForC".into()),
            "walked, then typed over"
        );
    }

    /// After a wrong-password refusal the box is empty and says so: the
    /// refused password cannot go again unchanged, by Enter or by Backspace
    /// then Enter.
    #[test]
    fn a_wrong_password_never_goes_again_unchanged() {
        for keys in [vec![enter()], vec![backspace(), enter()]] {
            let (mut f, _) = Form::with_saved();
            f.filled();
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
            f.login.error = Some("The zone refused the login: Bad password.".into());
            f.back(WRONG);
            assert!(f.login.password.is_empty());
            assert!(
                f.login
                    .error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("Wrong password")),
                "says so first: {:?}",
                f.login.error
            );
            for k in keys {
                assert!(f.frame(&[k]).is_none());
            }
            sends_nothing(&mut f);
        }
    }

    /// A store that cannot be read -- an error, or no answer at all in time --
    /// leaves Play on the form with a message; it never sends an empty box.
    #[test]
    fn an_unreadable_store_sends_nothing() {
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        mem.lock(true);
        let mut f = Form::new(mem.clone());
        f.idle(600);
        f.wait_frames(20);
        assert!(f.frame(&[enter()]).is_none());
        sends_nothing(&mut f);
        assert_eq!(
            f.login.error.as_deref(),
            Some("Couldn't read your saved password; type it")
        );

        // A store that never says whether it is there at all.
        let (_never, rx) = std::sync::mpsc::channel();
        let mut f = Form::new(mem);
        f.vault = Vault::Asking(rx, f.now);
        f.idle(600);
        assert!(f.frame(&[enter()]).is_none(), "Play waits");
        f.idle(HOLD_LIMIT.as_millis() as u64 + 100);
        sends_nothing(&mut f);
    }

    /// A click on a zone row picks the zone drawn there when the player saw
    /// it, though pings re-sorted the list before the click was read.
    #[test]
    fn a_click_picks_the_zone_that_was_drawn() {
        let (mut f, _) = Form::with_saved();
        f.drawn = Some(vec![(0, A.to_string()), (1, B.to_string())]);
        f.browser.zones.reverse();
        assert!(f.click(Spot::Zone(1), &[]).is_none());
        assert_eq!(f.login.server, B, "the row drawn second, now first");
        assert_eq!(f.browser.zones[f.browser.selected].address, B);
    }

    /// Pins the rule rather than guarding a code path: the save reads only the
    /// form, which a redirect never changes, so the password goes under the
    /// name on the form, the one entry every zone is offered, whatever
    /// server the connection was sent on to.
    #[test]
    fn a_redirected_login_is_saved_under_the_zone_picked() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.type_text("NewOne7");
        assert_eq!(f.play(&[enter()]), (A.into(), "NewOne7".into()));
        // The connection was redirected; the form, and so the save, still
        // names zone A.
        let store: Arc<dyn PasswordStore> = mem.clone();
        settle(&store, &f.login)
            .expect("ticked, so saved")
            .recv_timeout(Duration::from_secs(5))
            .expect("saved");
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some("NewOne7")
        );
        assert_eq!(
            mem.load("pilot@redirected.example:5000").expect("read"),
            None,
            "nothing under the server redirected to"
        );
    }

    /// A password typed before the store had looked, refused as wrong: the
    /// saved password -- perhaps that very one -- is not offered in its place,
    /// and Enter sends nothing.
    #[test]
    fn any_wrong_password_refusal_closes_the_saved_one() {
        let (mut f, _) = Form::with_saved();
        f.type_text(SAVED);
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        assert!(f.frame(&[enter()]).is_none());
        sends_nothing(&mut f);
        f.wait_frames(60);
        assert!(f.login.password.is_empty(), "not refilled");
    }

    /// Enter and then a key that walks the list, in one frame: the Zone field
    /// as it was is played, not a row walked to after the Enter.
    #[test]
    fn keys_after_enter_on_the_list_choose_nothing() {
        let mem = Arc::new(MemoryStore::default());
        let mut f = Form::new(mem);
        f.login.server = "zone-c.example:5000".into();
        f.idle(1000);
        f.type_text("pwForC");
        f.login.focus_zones();
        let choice = f.frame(&[enter(), Stroke::press(KeyCode::ArrowDown)]);
        match choice {
            Some(Choice::Connect(o)) => {
                assert_eq!(
                    (o.server.as_str(), o.password.as_str()),
                    ("zone-c.example:5000", "pwForC")
                );
            }
            _ => panic!("Play should connect"),
        }
    }

    /// Walking the list and clicking Remember's box in one frame unticks the
    /// name the tick was shown for: its one saved password goes.
    #[test]
    fn an_untick_belongs_to_the_name_it_was_shown_for() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        // Well after the store ticked it: an untick meant as one.
        f.idle(800);
        f.login.focus_zones();
        f.click(
            Spot::Field(Field::Remember),
            &[Stroke::press(KeyCode::ArrowDown)],
        );
        f.wait_frames(30);
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            None,
            "A's went"
        );
    }

    /// With no password store on the machine, a password brought back with
    /// the form still leaves when the zone changes.
    #[test]
    fn with_no_store_a_returned_password_leaves_on_a_zone_change() {
        let mem = Arc::new(MemoryStore::default());
        let mut f = Form::new(mem);
        f.vault = Vault::None;
        f.type_text("abc");
        assert_eq!(f.play(&[enter()]), (A.into(), "abc".into()));
        f.back(None);
        assert_eq!(f.login.password, "abc");
        f.walk_to_zone_b();
        f.frame(&[]);
        assert!(f.login.password.is_empty());
    }

    /// A click and a key that walks the list, in one frame: the click wins.
    /// A zone row clicked is the zone played; Play clicked plays the zone the
    /// player was looking at.
    #[test]
    fn a_click_is_not_moved_by_a_walking_key_in_its_frame() {
        let mem = Arc::new(MemoryStore::default());
        let mut f = Form::new(mem.clone());
        f.idle(1000);
        f.type_text("pwForA");
        f.login.focus_zones();
        f.login.server = B.into();
        let choice = f.click(Spot::Zone(0), &[Stroke::press(KeyCode::ArrowDown), enter()]);
        match choice {
            Some(Choice::Connect(o)) => {
                assert_eq!((o.server.as_str(), o.password.as_str()), (A, "pwForA"))
            }
            _ => panic!("Play should connect"),
        }

        let (mut f, _) = Form::with_saved();
        f.filled();
        f.login.focus_zones();
        let choice = f.click(
            Spot::Play,
            &[Stroke::press(KeyCode::ArrowDown).repeated(true)],
        );
        match choice {
            Some(Choice::Connect(o)) => {
                assert_eq!((o.server.as_str(), o.password.as_str()), (A, SAVED))
            }
            _ => panic!("Play should connect"),
        }
    }

    /// A held Enter's repeat ahead of a walking key does not swallow the walk:
    /// only Enter going down plays.
    #[test]
    fn a_repeated_enter_does_not_stop_the_list_walking() {
        let mem = Arc::new(MemoryStore::default());
        let mut f = Form::new(mem);
        f.login.focus_zones();
        f.frame(&[enter().repeated(true), Stroke::press(KeyCode::ArrowDown)]);
        assert_eq!(f.login.server, B);
    }

    /// A saved password longer than a login can send (an older build kept up
    /// to 64 characters) fills the box only as far as a login sends it, and
    /// the form says so. Refused as wrong by the zone picked, it is deleted:
    /// this client can never send more of it than was just refused, so kept
    /// it could only be offered again, one Enter from another wrong try. The
    /// command line's password is cut the same way.
    #[test]
    fn a_saved_password_longer_than_a_login_sends() {
        let long = "x".repeat(40);
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), &long)
            .expect("saved");
        let mut f = Form::new(mem.clone());
        f.until(|l| !l.password.is_empty());
        assert_eq!(f.login.password, "x".repeat(31), "as far as a login sends");
        assert!(!f.login.saved_in_box);
        assert!(f.login.cut_in_box);
        let said = f.login.error.clone().unwrap_or_default();
        assert!(said.contains("longer"), "the form says so: {said:?}");
        assert_eq!(f.play(&[enter()]), (A.into(), "x".repeat(31)));
        f.back(WRONG);
        f.frame(&[]);
        assert!(
            gone_from(&mem, &account("Pilot").expect("a name")),
            "deleted"
        );

        // Typed over, it is the player's: refused, the saved one is not
        // what was tried, and stays.
        mem.save(&account("Pilot").expect("a name"), &long)
            .expect("saved");
        let mut f = Form::new(mem.clone());
        f.until(|l| !l.password.is_empty());
        f.type_text("other1");
        assert!(!f.login.cut_in_box);
        assert_eq!(f.play(&[enter()]), (A.into(), "other1".into()));
        f.back(WRONG);
        f.wait_frames(30);
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(long.as_str()),
            "typed over: kept"
        );

        let base = ServerOptions {
            password: "y".repeat(40),
            ..Login::default().into_base()
        };
        let l = Login::load(None, None, Box::new(base));
        assert_eq!(l.password, "y".repeat(31), "the command line's, cut too");
    }

    /// The form a zone and name on the command line open with no password, as
    /// `App` lays it out, its Enter held back for a moment as `App` does.
    fn command_line_form(store: Arc<dyn PasswordStore>) -> Form {
        let mut f = Form::new(store);
        let z = ServerOptions {
            server: A.into(),
            name: "Pilot".into(),
            ..Login::default().into_base()
        };
        f.login.as_command_line(&z);
        f.guard = EnterGuard::new(f.now, false);
        f
    }

    /// A zone and name on the command line with no password never log in by
    /// themselves: the saved password fills the box, and nothing goes until
    /// Enter -- a saved password that fits, one cut to fit the box, and none
    /// at all, for which Enter asks for one.
    #[test]
    fn a_zone_named_with_no_password_fills_the_box_and_waits_for_enter() {
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = command_line_form(mem);
        f.wait_frames(300);
        assert_eq!(f.login.password, SAVED, "filled in");
        assert!(f.hold.is_none(), "and nothing waiting to go");
        assert_eq!(
            f.play(&[enter()]),
            (A.into(), SAVED.into()),
            "Enter sends it"
        );

        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), &"x".repeat(40))
            .expect("saved");
        let mut f = command_line_form(mem);
        f.wait_frames(300);
        assert_eq!(f.login.password, "x".repeat(31), "filled, cut to fit");
        assert_eq!(f.play(&[enter()]), (A.into(), "x".repeat(31)));

        let mut f = command_line_form(Arc::new(MemoryStore::default()));
        f.wait_frames(300);
        assert!(f.login.password.is_empty(), "nothing saved, nothing filled");
        assert_eq!(f.login.focused(), Field::Password, "the box waits");
        assert!(f.frame(&[enter()]).is_none(), "Enter on it sends nothing");
        assert_eq!(f.login.error.as_deref(), Some("Enter your password"));
        f.type_text("typed");
        assert_eq!(f.play(&[enter()]), (A.into(), "typed".into()));
    }

    /// A password typed before the store had filled the box, the same as the
    /// saved one, refused as wrong by the zone picked: the saved copy has just
    /// been proved wrong too, and is deleted, so the next start does not offer
    /// it. The same for the first 31 characters of a saved password cut to fit.
    /// A different password refused leaves the saved one; and so does the
    /// same one refused by a server a redirect led to.
    #[test]
    fn a_refused_password_equal_to_the_saved_one_deletes_it() {
        let long = format!("{SAVED}{}", "z".repeat(30));
        for (saved, typed) in [
            (SAVED.to_string(), SAVED.to_string()),
            (long.clone(), long[..31].to_string()),
        ] {
            let mem = Arc::new(MemoryStore::default());
            mem.save(&account("Pilot").expect("a name"), &saved)
                .expect("saved");
            let mut f = Form::new(mem.clone());
            // Typed at once, before the store has been asked.
            f.type_text(&typed);
            assert_eq!(f.login.password_source(), "typed");
            assert_eq!(f.play(&[enter()]), (A.into(), typed.clone()));
            f.back(WRONG);
            f.frame(&[]);
            assert!(
                gone_from(&mem, &account("Pilot").expect("a name")),
                "{typed:?}: deleted"
            );
        }

        let (mut f, mem) = Form::with_saved();
        f.type_text("Different1");
        assert_eq!(f.play(&[enter()]), (A.into(), "Different1".into()));
        f.back(WRONG);
        f.wait_frames(30);
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "a different one refused: kept"
        );

        let (mut f, mem) = Form::with_saved();
        f.type_text(SAVED);
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.recall = back_on_the_form(
            &mut f.login,
            LoginEnd {
                refused: WRONG,
                redirected: true,
            },
            &f.vault,
        );
        f.wait_frames(30);
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "refused by a redirect's server: kept"
        );
    }

    /// The window closed in the very frame the form comes back after the saved
    /// password was refused as wrong -- or the program stopped before the form
    /// was drawn again: the delete has already been handed to the store as the
    /// form came back, and the wait at exit sees it through. Next start, the
    /// refused password is not offered. The same for a typed one the same as
    /// the saved one.
    #[test]
    fn a_refused_saved_password_is_deleted_even_if_the_window_closes_at_once() {
        for typed in [false, true] {
            let (mut f, mem) = Form::with_saved();
            if typed {
                f.login.password.clear();
                f.type_text(SAVED);
            } else {
                f.filled();
            }
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
            f.back_at_once(WRONG);
            // No frame of the form: the window closes, and the program waits
            // for the store as it does at exit.
            remember::finish_pending(Duration::from_secs(2));
            assert_eq!(
                mem.load(&account("Pilot").expect("a name")).expect("read"),
                None,
                "typed: {typed}"
            );
        }
    }

    /// A save the store refuses is said on the form, and what is in the box
    /// is not marked as the saved password; one it makes is marked, once made.
    #[test]
    fn a_save_is_marked_only_once_made_and_a_refused_one_is_shown() {
        use oss_proto::s2c::login_code;
        for refuse in [false, true] {
            let (mut f, mem) = Form::with_saved();
            f.filled();
            f.login.password.clear();
            f.type_text("Right9");
            assert_eq!(f.play(&[enter()]), (A.into(), "Right9".into()));
            mem.lock(refuse);
            let store: Arc<dyn PasswordStore> = mem.clone();
            entered(
                &mut f.login,
                Some(&store),
                Some(login_code::OK),
                Some("Pilot"),
            );
            remember::finish_pending(Duration::from_secs(2));
            mem.lock(false);
            f.back(None);
            let error = f.login.error.clone().unwrap_or_default();
            assert_eq!(f.login.saved_in_box, !refuse, "refused: {refuse}");
            assert_eq!(
                error.contains("Couldn't save the password"),
                refuse,
                "refused: {refuse}: {error:?}"
            );
            let kept = mem.load(&account("Pilot").expect("a name")).expect("read");
            assert_eq!(kept.as_deref(), Some(if refuse { SAVED } else { "Right9" }));
        }
    }

    /// A delete the store refuses -- of a saved password the zone refused,
    /// or on unticking Remember -- is said on the form.
    #[test]
    fn a_delete_the_store_refuses_is_shown() {
        // The zone refuses the saved password.
        let (mut f, mem) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        mem.lock(true);
        f.back_at_once(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        mem.lock(false);
        f.wait_frames(2);
        let error = f.login.error.clone().unwrap_or_default();
        assert!(error.starts_with("Wrong password"), "{error:?}");
        assert!(
            error.contains("Couldn't delete the saved password"),
            "{error:?}"
        );
        // A typed password equal to the saved one, refused.
        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.login.password.clear();
        f.type_text(SAVED);
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        mem.lock(true);
        f.back_at_once(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        mem.lock(false);
        f.wait_frames(2);
        let error = f.login.error.clone().unwrap_or_default();
        assert!(
            error.contains("Couldn't delete the saved password"),
            "{error:?}"
        );
        // Remember unticked.
        let (mut f, mem) = Form::with_saved();
        f.filled();
        mem.lock(true);
        f.login.toggle_remember();
        f.frame(&[]);
        remember::finish_pending(Duration::from_secs(2));
        mem.lock(false);
        f.wait_frames(2);
        let error = f.login.error.clone().unwrap_or_default();
        assert!(
            error.contains("Couldn't delete the saved password"),
            "{error:?}"
        );
    }

    /// A new password sent to the zone from the game deletes the saved one
    /// for this name, for every zone, and empties the box: back on the form,
    /// Play takes neither the old password nor the saved one.
    #[test]
    fn a_new_password_sent_from_the_game_deletes_the_saved_one() {
        use oss_proto::s2c::login_code;
        let (mut f, mem) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        let store: Arc<dyn PasswordStore> = mem.clone();
        entered(
            &mut f.login,
            Some(&store),
            Some(login_code::OK),
            Some("Pilot"),
        );
        // In the game: ?password=New
        a_new_password_was_sent(&mut f.login, &f.vault);
        assert!(
            gone_from(&mem, &account("Pilot").expect("a name")),
            "deleted"
        );
        f.back(None);
        f.wait_frames(20);
        assert_eq!(f.login.password, "", "the box is empty");
        assert!(f.frame(&[enter()]).is_none(), "Play sends nothing");
    }

    /// A run that went straight into a zone from the command line has no form;
    /// a new password sent from its game deletes the saved one for its name
    /// and zone all the same, and the form it comes back to has an empty box,
    /// not the old password the command line gave.
    #[test]
    fn a_new_password_sent_from_a_game_with_no_form_deletes_the_saved_one() {
        let (f, mem) = Form::with_saved();
        let options = crate::cli::parse_args(
            ["--server", A, "--name", "Pilot", "--password", "Old1"]
                .into_iter()
                .map(String::from),
            &oss_session::security::MechanismRegistry::builtin(),
        )
        .expect("parsed")
        .expect("options");
        let mut front_end = None;
        a_new_password_was_sent(
            front_end.get_or_insert_with(|| form_for_run(&options)),
            &f.vault,
        );
        assert!(
            gone_from(&mem, &account("Pilot").expect("a name")),
            "deleted"
        );
        let login = front_end.expect("a form");
        assert_eq!((login.name.as_str(), login.server.as_str()), ("Pilot", A));
        assert_eq!(login.password, "", "the box is empty");
    }

    /// A `?password=` line typed in the game goes the whole way: the chat
    /// line parses, is sent, says it changed the player's password, and the
    /// app deletes the saved one for the name. A line that changes
    /// nothing deletes nothing. The run went straight in, so the form is made
    /// as the change arrives.
    #[test]
    fn a_password_line_typed_in_the_game_reaches_the_delete() {
        use crate::game::chat::{self, ChatContext, Line};
        use crate::game::sandbox::send_chat_line;
        let (f, mem) = Form::with_saved();
        let options = crate::cli::parse_args(
            ["--server", A, "--name", "Pilot", "--password", "Old1"]
                .into_iter()
                .map(String::from),
            &oss_session::security::MechanismRegistry::builtin(),
        )
        .expect("parsed")
        .expect("options");
        // Somewhere the line can go that is not a zone: nothing answers.
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").expect("a local socket");
        let opts = ServerOptions {
            server: sink.local_addr().expect("addr").to_string(),
            name: "Pilot".into(),
            password: "Old1".into(),
            ..Login::default().into_base()
        };
        let mut net =
            Online::connect(&opts, (800, 600), &Supplied::default()).expect("a local socket");
        let ctx = ChatContext {
            players: &[],
            selected: None,
            team: None,
            last_private: None,
            squad: "",
        };
        let mut type_in_the_game = |line: &str| -> bool {
            let Line::Chat {
                kind, target, text, ..
            } = chat::parse(line, &ctx)
            else {
                panic!("{line:?} is a chat line");
            };
            send_chat_line(&mut net, kind, target, &text, 0)
        };
        let mut front_end = None;

        let mut changed = type_in_the_game("hello");
        password_changed_in_the_game(&mut changed, &mut front_end, &options, &f.vault);
        assert!(front_end.is_none(), "nothing to act on");
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "kept"
        );

        let mut changed = type_in_the_game("?password=New9");
        assert!(changed, "the line says it changed the password");
        password_changed_in_the_game(&mut changed, &mut front_end, &options, &f.vault);
        assert!(!changed, "taken once");
        assert!(
            gone_from(&mem, &account("Pilot").expect("a name")),
            "deleted"
        );
        let login = front_end.expect("a form");
        assert_eq!((login.name.as_str(), login.server.as_str()), ("Pilot", A));
        assert_eq!(login.password, "", "the box is empty");
    }

    /// A run that went straight into a zone with `--password` and was refused
    /// as a wrong password ends with no form. The saved password for the name
    /// and zone is deleted all the same when it is the one refused -- not
    /// when another was given, and not when the refusal came from a server
    /// the zone redirected to.
    #[test]
    fn a_straight_in_start_refused_as_wrong_deletes_the_same_saved_password() {
        for (given, redirected, deleted) in [
            (SAVED, false, true),
            ("Other1", false, false),
            (SAVED, true, false),
        ] {
            let (f, mem) = Form::with_saved();
            let options = crate::cli::parse_args(
                ["--server", A, "--name", "Pilot", "--password", given]
                    .into_iter()
                    .map(String::from),
                &oss_session::security::MechanismRegistry::builtin(),
            )
            .expect("parsed")
            .expect("options");
            let mut front_end = None;
            refused_with_no_form(
                &mut front_end,
                LoginEnd {
                    refused: WRONG,
                    redirected,
                },
                &options,
                &f.vault,
            );
            remember::finish_pending(Duration::from_secs(2));
            let case = format!("{given:?}, redirected {redirected}");
            assert_eq!(
                mem.load(&account("Pilot").expect("a name"))
                    .expect("read")
                    .is_none(),
                deleted,
                "{case}"
            );
            assert!(front_end.is_some(), "kept with the run: {case}");
        }
    }

    /// A store job refused while the game is on screen is said in the game,
    /// once, and still waits for the form: a player who leaves from the game
    /// has seen it, and one who goes back to the form finds it there.
    #[test]
    fn a_store_refusal_is_said_in_the_game_and_kept_for_the_form() {
        let (mut f, mem) = Form::with_saved();
        let store = f.vault.store().expect("a store");
        mem.lock(true);
        let _ = remember::forget(
            &store,
            account("Pilot").expect("a name"),
            remember::Note::none(),
        );
        remember::finish_pending(Duration::from_secs(2));
        mem.lock(false);
        let said = remember::refusals_for_the_game(&store);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("Couldn't delete the saved password"),
            "{said:?}"
        );
        assert!(
            remember::refusals_for_the_game(&store).is_empty(),
            "said once"
        );
        f.wait_frames(2);
        let error = f.login.error.clone().unwrap_or_default();
        assert!(
            error.contains("Couldn't delete the saved password"),
            "{error:?}"
        );
    }

    /// Entering the game reopens the account to the store: a password typed
    /// after a wrong-password refusal, let in and saved, is offered next time.
    /// A login let in unchecked ("no scores kept") saves nothing, so the box
    /// the player typed in stays theirs until the checked one is saved.
    #[test]
    fn entering_reopens_the_account_and_saves_only_a_checked_password() {
        use oss_proto::s2c::login_code;
        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.type_text("typo");
        assert_eq!(f.play(&[enter()]), (A.into(), "typo".into()));
        f.back(WRONG);
        f.type_text("Right9");
        assert!(matches!(f.frame(&[enter()]), Some(Choice::Connect(_))));
        let store: Arc<dyn PasswordStore> = mem.clone();
        entered(
            &mut f.login,
            Some(&store),
            Some(login_code::NO_SCORES),
            Some("Pilot"),
        );
        entered(
            &mut f.login,
            Some(&store),
            Some(login_code::OK),
            Some("^Pilot"),
        );
        f.wait_frames(10);
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "unchecked: not saved"
        );
        entered(
            &mut f.login,
            Some(&store),
            Some(login_code::OK),
            Some("Pilot"),
        )
        .expect("checked and ticked: saved")
        .recv_timeout(Duration::from_secs(5))
        .expect("saved");
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some("Right9")
        );
        f.back(None);
        f.walk_to_zone_b();
        f.frame(&[]);
        f.login.focus_zones();
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        assert_eq!(f.login.server, A);
        f.until(|l| l.recalled.is_some());
        assert_eq!(f.login.password, "Right9", "offered again");
    }

    /// The form says which field has a character no zone can receive, and
    /// shows the name's character -- never one of the password's.
    #[test]
    fn a_password_character_is_never_shown() {
        let mem = Arc::new(MemoryStore::default());
        let mut f = Form::new(mem);
        f.idle(1000);
        f.type_text("pw\u{142}");
        assert!(f.frame(&[enter()]).is_none());
        let said = f.login.error.clone().unwrap_or_default();
        assert!(
            said.contains("password") && !said.contains('\u{142}'),
            "{said:?}"
        );
    }

    /// A delete asked for while the machine is still being asked whether it
    /// has a password store waits on the form, and is made once the store
    /// answers; with no store on the machine it is owed.
    #[test]
    fn a_delete_asked_for_before_the_store_is_known_waits_for_it() {
        let (mut f, mem) = Form::with_saved();
        f.login.remember = true;
        f.login.toggle_remember();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut vault = Vault::Asking(rx, Instant::now());
        hand_deletes_to_the_store(&mut f.login, None, &vault);
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "not yet: no store is known"
        );
        let store: Arc<dyn PasswordStore> = mem.clone();
        tx.send(Some(store)).expect("sent");
        vault.wait(Duration::from_secs(2));
        hand_deletes_to_the_store(&mut f.login, None, &vault);
        assert!(
            gone_from(&mem, &account("Pilot").expect("a name")),
            "made once it is known"
        );

        // No store on the machine: the delete is owed, on the form and in
        // `login.ini`, for the first start with one.
        let (dir, ini) = ini_for("no-store-untick");
        let (mut f, _mem) = Form::with_saved();
        f.login.file = Some(ini.clone());
        f.login.remember = true;
        f.login.toggle_remember();
        hand_deletes_to_the_store(&mut f.login, None, &Vault::None);
        assert_eq!(f.login.take_forget(), None, "handed over");
        assert_eq!(f.login.delete_owed, vec![account("Pilot").expect("a name")]);
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(file.contains("delete owed = pilot"), "{file:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn gone_from(mem: &MemoryStore, who: &str) -> bool {
        let start = Instant::now();
        while mem.load(who).expect("read").is_some() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(2));
        }
        mem.load(who).expect("read").is_none()
    }

    /// A click or Space aimed at an unticked Remember, landing as the store
    /// fills the box and ticks it -- in the same frame, or a moment after --
    /// confirms the tick: nothing is deleted. Well after, it unticks.
    #[test]
    fn a_tick_the_store_has_just_set_is_confirmed_not_unticked() {
        for space in [false, true] {
            for wait_ms in [0u64, 300] {
                let gated = Arc::new(Gated::default());
                let _opens = OpensOnDrop(gated.clone());
                gated
                    .inner
                    .save(&account("Pilot").expect("a name"), SAVED)
                    .expect("saved");
                let mut f = Form::new(gated.clone());
                if space {
                    f.login.focus_on(Field::Remember);
                }
                f.idle(600);
                assert!(f.recall.looking());
                assert!(!f.login.remember, "what the player sees: unticked");
                gated.open();
                std::thread::sleep(Duration::from_millis(300));
                if wait_ms > 0 {
                    f.until(|l| l.remember);
                    f.idle(wait_ms);
                }
                if space {
                    f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
                } else {
                    f.click(Spot::Field(Field::Remember), &[]);
                }
                assert_eq!(f.login.password, SAVED);
                assert!(
                    f.login.remember,
                    "space {space}, {wait_ms} ms: still ticked"
                );
                f.wait_frames(20);
                assert_eq!(
                    gated
                        .inner
                        .load(&account("Pilot").expect("a name"))
                        .expect("read")
                        .as_deref(),
                    Some(SAVED),
                    "nothing deleted"
                );
            }
        }
        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.idle(1000);
        f.click(Spot::Field(Field::Remember), &[]);
        assert!(!f.login.remember, "well after: unticked");
        assert!(gone_from(&mem, &account("Pilot").expect("a name")));
    }

    /// Enter straight after the form comes back -- refused for any reason, a
    /// lock-out included, or timed out -- sends nothing: Enter is held back for
    /// a moment after the form changes. After that moment, it plays.
    #[test]
    fn enter_straight_after_the_form_comes_back_sends_nothing() {
        use oss_proto::s2c::login_code;
        for refused in [
            Some(login_code::SERVER_BUSY),
            Some(login_code::LOCKED),
            None,
        ] {
            let (mut f, _) = Form::with_saved();
            f.filled();
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
            f.back_at_once(refused);
            assert!(f.frame(&[enter()]).is_none(), "{refused:?}: at once");
            f.idle(520);
            assert_eq!(
                f.play(&[enter()]),
                (A.into(), SAVED.into()),
                "{refused:?}: later"
            );
        }
        // Enter held across the change is held back until it comes up.
        let mut guard = EnterGuard::new(Instant::now(), true);
        let later = Instant::now() + Duration::from_secs(2);
        assert!(
            guard.filter(&[enter()], true, later).is_empty(),
            "still held"
        );
        assert_eq!(guard.filter(&[enter()], false, later).len(), 1, "released");
    }

    /// A click on Play straight after the form comes back sends nothing
    /// either, as Enter does not: the second click of a double-click on Play,
    /// landing on the form the refusal brought back, would send the same
    /// login again. Keys typed in that frame still go in. After that moment,
    /// a click plays.
    #[test]
    fn a_click_on_play_straight_after_the_form_comes_back_sends_nothing() {
        use oss_proto::s2c::login_code;
        for refused in [Some(login_code::SERVER_BUSY), None] {
            let (mut f, _) = Form::with_saved();
            f.filled();
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
            f.back_at_once(refused);
            assert!(f.click(Spot::Play, &[]).is_none(), "{refused:?}: at once");
            f.idle(520);
            match f.click(Spot::Play, &[]) {
                Some(Choice::Connect(o)) => {
                    assert_eq!((o.server.as_str(), o.password.as_str()), (A, SAVED));
                }
                other => panic!("{refused:?}: later, Play should connect: {other:?}"),
            }
        }
        // A letter typed in the frame of a held-back click is not lost.
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("ab");
        assert!(matches!(f.frame(&[enter()]), Some(Choice::Connect(_))));
        f.back_at_once(Some(login_code::SERVER_BUSY));
        assert!(f.click(Spot::Play, &[key('c')]).is_none());
        assert_eq!(
            f.login.password, "c",
            "the key replaced the returned password"
        );
    }

    /// A stray letter on the saved password, then Enter, sends the letter: the
    /// stars visibly changed and the player pressed the keys. The saved
    /// password is kept.
    #[test]
    fn a_stray_letter_then_enter_sends_the_letter() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.frame(&[key('x')]);
        assert_eq!(f.play(&[enter()]), (A.into(), "x".into()));
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED)
        );
    }

    /// A password the command line put on the form is replaced by the first
    /// key, not added to.
    #[test]
    fn a_command_line_password_on_the_form_is_replaced() {
        let mut base = Login::default().into_base();
        base.password = "FromCli1".into();
        base.name = "Pilot".into();
        base.server = A.into();
        let mut login = Login::load(None, None, Box::new(base));
        login.set_vault(true);
        login.focus_on(Field::Password);
        let mut f = Form::new(Arc::new(MemoryStore::default()));
        f.login = login;
        f.type_text("typed");
        assert_eq!(f.play(&[enter()]), (A.into(), "typed".into()));
    }

    /// A password the command line put on the form with no name anywhere --
    /// a first run, or a fresh settings folder: the first key typed into the
    /// box replaces it, as when a name was known, rather than being added to
    /// it. And it is the command line's zone's: picking another zone takes it
    /// out, so it never goes to a zone it was not given for.
    #[test]
    fn a_command_line_password_with_no_name_is_replaced_and_stays_with_its_zone() {
        let given = || {
            let mut base = Login::default().into_base();
            base.password = "FromCli1".into();
            base.server = A.into();
            let mut login = Login::load(None, None, Box::new(base));
            assert!(login.name.is_empty(), "no name anywhere");
            login.set_vault(true);
            login.focus_on(Field::Name);
            let mut f = Form::new(Arc::new(MemoryStore::default()));
            f.login = login;
            f
        };

        let mut f = given();
        f.type_text("Pilot");
        assert_eq!(f.login.password_source(), "from the command line");
        f.frame(&[tab()]);
        assert_eq!(f.login.focused(), Field::Password);
        f.type_text("typed");
        assert_eq!(f.play(&[enter()]), (A.into(), "typed".into()), "replaced");

        // Untouched, it goes to the zone it was given with.
        let mut f = given();
        f.type_text("Pilot");
        assert_eq!(f.play(&[enter()]), (A.into(), "FromCli1".into()));

        // Another zone picked: it leaves the box, and nothing goes.
        let mut f = given();
        f.type_text("Pilot");
        f.walk_to_zone_b();
        f.frame(&[]);
        assert!(f.login.password.is_empty(), "not for zone B");
        assert!(f.frame(&[enter()]).is_none(), "nothing sent");
        f.wait_frames(30);
        assert!(f.hold.is_none());
    }

    /// A password of nothing but spaces -- a Space pressed on the saved
    /// password, meant for the Remember line, say -- is not sent: Play stays
    /// on the form and asks for a password, as for an empty one. Spaces with
    /// something else go as typed.
    #[test]
    fn a_password_of_only_spaces_is_not_sent() {
        for spaces in [" ", "   "] {
            let (mut f, _) = Form::with_saved();
            f.filled();
            f.type_text(spaces);
            assert_eq!(f.login.password, spaces);
            assert!(f.frame(&[enter()]).is_none(), "{spaces:?}: nothing sent");
            assert_eq!(f.login.error.as_deref(), Some("Enter your password"));
            f.wait_frames(30);
        }
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("a b ");
        assert_eq!(f.play(&[enter()]), (A.into(), "a b ".into()));
    }

    /// After a connect that could not start, the password is replaced by the
    /// first key, as after any login that came back.
    #[test]
    fn after_a_connect_error_retyping_replaces_the_password() {
        let mut f = Form::new(Arc::new(MemoryStore::default()));
        f.idle(1000);
        f.type_text("first1");
        assert_eq!(f.play(&[enter()]), (A.into(), "first1".into()));
        // As the app does when the connection cannot even start.
        f.login.error = Some("zone-a.example:5000: no such host".into());
        f.login.came_back(false, true);
        f.type_text("second");
        assert_eq!(f.play(&[enter()]), (A.into(), "second".into()));
    }

    /// A zone that refuses every login with `code`, over real UDP, and keeps
    /// the passwords it was sent.
    struct Refuser {
        socket: std::net::UdpSocket,
        net: oss_net::Server<std::net::SocketAddr>,
        code: u8,
        start: Instant,
        passwords: Vec<String>,
    }

    impl Refuser {
        fn bind(code: u8) -> Self {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
            socket.set_nonblocking(true).expect("nonblocking");
            let mut net = oss_net::Server::new(oss_net::Config::server());
            net.add_acceptor(Box::new(oss_net::VieAcceptor::default()));
            Self {
                socket,
                net,
                code,
                start: Instant::now(),
                passwords: Vec::new(),
            }
        }

        fn addr(&self) -> std::net::SocketAddrV4 {
            match self.socket.local_addr().expect("addr") {
                std::net::SocketAddr::V4(a) => a,
                _ => panic!("v4"),
            }
        }

        fn pump(&mut self) {
            use oss_proto::Packet;
            let mut buf = vec![0u8; 2048];
            loop {
                match self.socket.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        let now = self.start.elapsed().as_millis() as u64;
                        self.net.handle_datagram(now, from, &buf[..n]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => continue,
                }
            }
            let now = self.start.elapsed().as_millis() as u64;
            self.net.tick(now);
            while let Some((from, ev)) = self.net.poll_event() {
                if let oss_net::Event::Packet(p) = ev
                    && let Ok(oss_proto::C2SPacket::Login(l)) = oss_proto::C2SPacket::decode(&p)
                {
                    self.passwords
                        .push(l.password.to_str().unwrap_or("?").trim().to_string());
                    let mut out = Vec::new();
                    oss_proto::s2c::LoginResponse {
                        code: self.code,
                        server_version: 134,
                        ..Default::default()
                    }
                    .encode(&mut out);
                    self.net.send(&from, &out, true);
                }
            }
            while let Some((to, d)) = self.net.poll_transmit() {
                let _ = self.socket.send_to(&d, to);
            }
        }
    }

    /// A store that counts what is asked of it.
    #[derive(Default)]
    struct Counting {
        inner: MemoryStore,
        forgets: Mutex<Vec<String>>,
        saves: Mutex<Vec<String>>,
    }

    impl PasswordStore for Counting {
        fn accounts(&self) -> Result<Vec<String>, StoreError> {
            self.inner.accounts()
        }
        fn save(&self, who: &str, password: &str) -> Result<(), StoreError> {
            self.saves.lock().expect("s").push(who.to_string());
            self.inner.save(who, password)
        }
        fn load(&self, who: &str) -> Result<Option<String>, StoreError> {
            self.inner.load(who)
        }
        fn forget(&self, who: &str) -> Result<(), StoreError> {
            self.forgets.lock().expect("f").push(who.to_string());
            self.inner.forget(who)
        }
    }

    /// A form on the zone at `address`, a real one, with SAVED kept for it.
    fn form_on(address: &str) -> (Form, Arc<Counting>) {
        let store = Arc::new(Counting::default());
        store
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(store.clone());
        f.login.server = address.into();
        f.browser.zones = vec![zone("A", address), zone("B", B)];
        (f, store)
    }

    /// Pumps the connection and the zones until the connection fails or is
    /// ready, as the connecting screen does (`conn.net.pump()` each frame).
    fn pump_to_the_end(
        net: &mut Online,
        a: Option<&mut oss_session::test_zone::TestZone>,
        refuser: &mut Refuser,
    ) {
        let mut a = a;
        let start = Instant::now();
        while net.error.is_none() && !net.ready() && start.elapsed() < Duration::from_secs(40) {
            if let Some(a) = a.as_mut() {
                a.pump();
            }
            refuser.pump();
            net.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The form back the way `App::frame` brings it back from the connecting
    /// screen (app.rs, `(Some(mut login), err)`): the error, then
    /// `back_on_the_form(&mut login, net.login_end())`, a new guard.
    fn back_as_the_app_does(f: &mut Form, net: &Online, give_up: Option<String>) {
        f.login.error = net.error.clone().or(give_up);
        f.recall = back_on_the_form(&mut f.login, net.login_end(), &f.vault);
        f.hold = None;
        f.guard = EnterGuard::new(f.now, false);
    }

    /// Over the wire: zone A lets the login in and sends the connection on
    /// to zone B, which refuses the password as wrong. The form comes back
    /// empty and says so; neither Enter nor a click on Play sends anything
    /// more; the saved password for A is not offered again on this form --
    /// though another name is, and a new form offers it again -- and it is
    /// not deleted.
    #[test]
    fn a_wrong_password_from_the_server_a_redirect_led_to() {
        let settings = oss_sim::ArenaSettings::default().to_client_settings();
        let mut a = oss_session::test_zone::TestZone::bind("127.0.0.1:0", "t.lvl", &[], &settings)
            .expect("zone a");
        let mut b = Refuser::bind(oss_proto::s2c::login_code::BAD_PASSWORD);
        a.redirect_to(Some((b.addr(), None)));
        let addr_a = a.local_addr().expect("a").to_string();
        let addr_b = b.addr().to_string();

        let (mut f, store) = form_on(&addr_a);
        f.filled();
        assert!(f.login.saved_in_box, "the saved password, untouched");
        let opts = f.connect_with(&[enter()]);
        assert_eq!(
            (opts.server.as_str(), opts.password.as_str()),
            (addr_a.as_str(), SAVED)
        );
        let mut net =
            Online::connect(&opts, (800, 600), &Supplied::default()).expect("a local socket");
        pump_to_the_end(&mut net, Some(&mut a), &mut b);

        assert!(net.error.is_some(), "refused: {:?}", net.status);
        assert!(net.redirected, "followed the redirect");
        assert_eq!(net.refused, WRONG);
        assert_eq!(net.connection().0, addr_b, "the connection is zone B's now");
        assert_eq!(b.passwords, vec![SAVED.to_string()], "B got it once");
        assert_eq!(
            net.login_end(),
            LoginEnd {
                refused: WRONG,
                redirected: true
            }
        );

        back_as_the_app_does(&mut f, &net, None);
        assert!(f.login.password.is_empty(), "emptied");
        let said = f.login.error.clone().unwrap_or_default();
        assert!(said.starts_with("Wrong password"), "said: {said:?}");
        // At once: Enter and a click on Play send nothing.
        assert!(f.frame(&[enter()]).is_none());
        assert!(f.click(Spot::Play, &[]).is_none());
        f.wait_frames(80);
        assert!(f.login.password.is_empty(), "not put back");
        assert!(f.login.recalled.is_none());
        assert!(!matches!(f.frame(&[enter()]), Some(Choice::Connect(_))));
        assert!(!matches!(
            f.click(Spot::Play, &[]),
            Some(Choice::Connect(_))
        ));
        std::thread::sleep(Duration::from_millis(100));
        remember::finish_pending(Duration::from_secs(2));
        assert!(
            store.forgets.lock().expect("f").is_empty(),
            "nothing forgotten: {:?}",
            store.forgets.lock().expect("f")
        );
        assert_eq!(
            store
                .load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED)
        );
        assert_eq!(b.passwords.len(), 1, "nothing more went to B");

        // Another zone and back: still not offered on this form.
        f.walk_to_zone_b();
        f.wait_frames(80);
        f.login.server = addr_a.clone();
        f.wait_frames(80);
        assert!(f.login.password.is_empty(), "back on A: still not offered");
        // Another name on the same zone is its own account: offered.
        store
            .inner
            .save(&account("Other").expect("a name"), "OtherPw99")
            .expect("saved");
        f.login.name = "Other".into();
        f.until(|l| l.recalled.is_some());
        assert_eq!(f.login.password, "OtherPw99");
        // A new form (a restart builds one from the file, which keeps no
        // refusals): offered again.
        let mut fresh = Form::new(store.clone());
        fresh.login.server = addr_a.clone();
        fresh.filled();
        assert_eq!(fresh.login.password, SAVED, "a new form offers it again");
        // A typed password that the zone lets in reopens the account.
        f.login.name = "Pilot".into();
        f.wait_frames(80);
        assert!(f.login.password.is_empty());
        f.login.focus_on(Field::Password);
        f.type_text("typed1");
        assert!(matches!(f.frame(&[enter()]), Some(Choice::Connect(_))));
        f.login.accepted();
        assert!(f.login.closed.is_empty(), "open again once let in");
    }

    /// Over the wire, the zone picked refusing the password as wrong itself:
    /// the untouched saved password is deleted, as before, and so is an entry
    /// an older version kept for the name in a zone.
    #[test]
    fn a_wrong_password_from_the_zone_picked_deletes_the_saved_one() {
        let mut a = Refuser::bind(oss_proto::s2c::login_code::BAD_PASSWORD);
        let addr_a = a.addr().to_string();
        let (mut f, store) = form_on(&addr_a);
        f.filled();
        remember::finish_pending(Duration::from_secs(2));
        let older = format!("pilot@{B}");
        store.inner.save(&older, SAVED).expect("saved");
        let opts = f.connect_with(&[enter()]);
        let mut net =
            Online::connect(&opts, (800, 600), &Supplied::default()).expect("a local socket");
        pump_to_the_end(&mut net, None, &mut a);
        assert_eq!(
            net.login_end(),
            LoginEnd {
                refused: WRONG,
                redirected: false
            }
        );
        back_as_the_app_does(&mut f, &net, None);
        assert!(f.login.password.is_empty());
        assert!(
            f.login
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("Wrong password"))
        );
        f.wait_frames(80);
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(
            *store.forgets.lock().expect("f"),
            vec![account("Pilot").expect("a name"), older]
        );
        assert_eq!(store.accounts().expect("listed"), Vec::<String>::new());
        assert!(f.login.password.is_empty());
    }

    /// The server a redirect led to refuses with something other than a
    /// wrong password (busy): nothing is emptied, closed or deleted.
    #[test]
    fn a_busy_answer_after_a_redirect_is_not_a_wrong_password() {
        let settings = oss_sim::ArenaSettings::default().to_client_settings();
        let mut a = oss_session::test_zone::TestZone::bind("127.0.0.1:0", "t.lvl", &[], &settings)
            .expect("zone a");
        let mut b = Refuser::bind(oss_proto::s2c::login_code::SERVER_BUSY);
        a.redirect_to(Some((b.addr(), None)));
        let addr_a = a.local_addr().expect("a").to_string();
        let (mut f, store) = form_on(&addr_a);
        f.filled();
        let opts = f.connect_with(&[enter()]);
        let mut net =
            Online::connect(&opts, (800, 600), &Supplied::default()).expect("a local socket");
        pump_to_the_end(&mut net, Some(&mut a), &mut b);
        assert!(net.redirected && net.refused == Some(oss_proto::s2c::login_code::SERVER_BUSY));
        back_as_the_app_does(&mut f, &net, None);
        assert_eq!(f.login.password, SAVED, "back with what was sent");
        assert!(f.login.closed.is_empty());
        f.wait_frames(80);
        assert!(store.forgets.lock().expect("f").is_empty());
    }

    /// The in-game shape (`App::frame`: `game.login_end()`, then
    /// `back_to_front_end(ended)`, which clears the error and calls
    /// `back_on_the_form`): zone A let the login in and the password was
    /// saved by `entered`; a redirect followed in the game ended in a real
    /// 0x02 from B.
    #[test]
    fn a_wrong_password_after_a_redirect_in_the_game() {
        let settings = oss_sim::ArenaSettings::default().to_client_settings();
        let mut a = oss_session::test_zone::TestZone::bind("127.0.0.1:0", "t.lvl", &[], &settings)
            .expect("zone a");
        let mut b = Refuser::bind(oss_proto::s2c::login_code::BAD_PASSWORD);
        a.redirect_to(Some((b.addr(), None)));
        let addr_a = a.local_addr().expect("a").to_string();
        let (mut f, store) = form_on(&addr_a);
        f.filled();
        let opts = f.connect_with(&[enter()]);
        // Zone A let the login in: what `App::frame` does on `net.ready()`.
        let dyn_store: Arc<dyn PasswordStore> = store.clone();
        let saving = entered(
            &mut f.login,
            Some(&dyn_store),
            Some(oss_proto::s2c::login_code::OK),
            Some("Pilot"),
        );
        assert!(saving.is_some() && f.login.saved_in_box);
        let mut net =
            Online::connect(&opts, (800, 600), &Supplied::default()).expect("a local socket");
        pump_to_the_end(&mut net, Some(&mut a), &mut b);
        let ended = net.login_end();
        assert_eq!(
            ended,
            LoginEnd {
                refused: WRONG,
                redirected: true
            }
        );
        // back_to_front_end
        f.login.error = None;
        f.recall = back_on_the_form(&mut f.login, ended, &f.vault);
        f.hold = None;
        f.guard = EnterGuard::new(f.now, false);
        assert!(f.login.password.is_empty());
        assert_eq!(f.login.error.as_deref(), Some("Wrong password"));
        f.wait_frames(80);
        assert!(f.login.password.is_empty());
        remember::finish_pending(Duration::from_secs(2));
        assert!(store.forgets.lock().expect("f").is_empty());
        assert_eq!(
            store
                .load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED)
        );
    }

    /// A click on Play at the edges of the moment: held back at 499 ms, plays
    /// at 500 ms; a click held back does not swallow the next one; the other
    /// buttons act at once; and Enter held from before holds back Enter only.
    #[test]
    fn a_click_on_play_at_the_edges_of_the_moment() {
        use oss_proto::s2c::login_code;
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back_at_once(Some(login_code::SERVER_BUSY));
        let t0 = f.now;
        let at = |f: &mut Form, ms: u64, spot: Spot| {
            f.now = t0 + Duration::from_millis(ms) - Duration::from_millis(16);
            f.click(spot, &[])
        };
        assert!(at(&mut f, 1, Spot::Play).is_none());
        assert!(at(&mut f, 250, Spot::Play).is_none());
        assert!(at(&mut f, 499, Spot::Play).is_none(), "499 ms: held");
        assert!(
            matches!(at(&mut f, 500, Spot::Play), Some(Choice::Connect(_))),
            "500 ms: plays"
        );
        // No Enter was ever pressed, so `filter` never cleared the guard:
        // a click is still let through long after.
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back_at_once(None);
        assert!(f.click(Spot::Play, &[]).is_none());
        f.idle(5000);
        assert!(matches!(f.click(Spot::Play, &[]), Some(Choice::Connect(_))));
        // The other buttons act at once (not logins).
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.back_at_once(None);
        assert!(matches!(f.click(Spot::Quit, &[]), Some(Choice::Quit)));
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.back_at_once(None);
        assert!(matches!(f.click(Spot::Sandbox, &[]), Some(Choice::Sandbox)));
        // Enter held from before the form came back, past 500 ms: Enter is
        // still held back, a click on Play is not.
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back_at_once(None);
        f.guard = EnterGuard::new(f.now, true);
        f.idle(600);
        assert!(matches!(f.click(Spot::Play, &[]), Some(Choice::Connect(_))));
    }

    /// A password typed over the saved one, let in and saved this run, then
    /// refused as wrong later, is deleted like one the store filled in.
    #[test]
    fn a_password_saved_this_run_then_refused_is_deleted() {
        use oss_proto::s2c::login_code;
        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.type_text("NewOne7");
        assert!(matches!(f.frame(&[enter()]), Some(Choice::Connect(_))));
        let store: Arc<dyn PasswordStore> = mem.clone();
        entered(
            &mut f.login,
            Some(&store),
            Some(login_code::OK),
            Some("Pilot"),
        )
        .expect("saved")
        .recv_timeout(Duration::from_secs(5))
        .expect("saved");
        f.back(None);
        assert_eq!(f.play(&[enter()]), (A.into(), "NewOne7".into()));
        f.back_at_once(WRONG);
        f.frame(&[]);
        assert!(gone_from(&mem, &account("Pilot").expect("a name")));
    }

    /// A name or password with a character outside plain English, refused as
    /// wrong, is told that names made with an older build may need re-making;
    /// a plain one is not.
    #[test]
    fn a_refusal_of_a_name_beyond_ascii_says_why_it_may_differ() {
        for (password, hinted) in [("caf\u{ea}1", true), ("plain1", false)] {
            let mut f = Form::new(Arc::new(MemoryStore::default()));
            f.idle(1000);
            f.type_text(password);
            assert_eq!(f.play(&[enter()]), (A.into(), password.into()));
            f.back(WRONG);
            let said = f.login.error.clone().unwrap_or_default();
            assert_eq!(said.contains("0.1.0-dev13"), hinted, "{said:?}");
            assert!(!said.contains('\u{ea}'), "no password character: {said:?}");
        }
    }

    /// A password beginning with NUL is empty to a zone, and is refused on the
    /// form as an empty one is.
    #[test]
    fn a_password_beginning_with_nul_is_never_sent() {
        let mut f = Form::new(Arc::new(MemoryStore::default()));
        f.idle(1000);
        f.login.password = "\0x".into();
        assert!(f.frame(&[enter()]).is_none());
        sends_nothing(&mut f);
    }

    /// The new-name question carries the older-build note when asked to.
    #[test]
    fn the_new_name_question_can_say_why_a_name_may_differ() {
        use crate::game::account::Prompt;
        let plain = Prompt::new_account(None, None);
        assert!(!plain.says(crate::game::login::OLDER_BUILD_HINT));
        let noted = Prompt::new_account(None, Some(crate::game::login::OLDER_BUILD_HINT));
        assert!(noted.says(crate::game::login::OLDER_BUILD_HINT));
    }

    /// The log line for a scripted key into the password box names no key.
    #[test]
    fn a_scripted_key_into_the_password_box_is_not_logged() {
        assert_eq!(pressed_line(KeyCode::KeyA, false), "--press: KeyA");
        assert!(!pressed_line(KeyCode::KeyA, true).contains("KeyA"));
    }

    /// Keys that do not type leave the saved password as it is: Tab away
    /// and back, Ctrl+V as the control character it is on Windows, Enter.
    /// Then typing replaces it.
    #[test]
    fn keys_that_do_not_type_leave_the_saved_password() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        let around = f.login.fields().len();
        for _ in 0..around {
            f.frame(&[tab()]);
        }
        assert_eq!(f.login.focused(), Field::Password, "all the way round");
        f.frame(&[Stroke::press(KeyCode::KeyV).typing('\u{16}')]);
        assert_eq!(f.login.password, SAVED);
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));

        let (mut f, _) = Form::with_saved();
        f.filled();
        for _ in 0..around {
            f.frame(&[tab()]);
        }
        f.type_text("abc");
        assert_eq!(f.play(&[enter()]), (A.into(), "abc".into()));
    }

    /// A shortcut's letter never reaches the box: Ctrl+V on Linux
    /// and Ctrl+V or Command+V on a Mac arrive as "v".
    #[test]
    fn a_shortcut_types_nothing() {
        assert_eq!(key_text("v", true, false, false), "", "Ctrl+V");
        assert_eq!(key_text("v", false, false, true), "", "Command+V");
        assert_eq!(key_text("v", false, false, false), "v");
        assert_eq!(key_text("V", false, false, false), "V", "Shift types");
        let alt = key_text("v", false, true, false);
        if cfg!(target_os = "macos") {
            assert_eq!(alt, "v", "Option types on a Mac");
        } else {
            assert_eq!(alt, "", "Alt+V is a shortcut on Windows and Linux");
        }
        let altgr = key_text("\u{20ac}", true, true, false);
        if cfg!(windows) {
            assert_eq!(altgr, "\u{20ac}", "AltGr types on Windows");
        } else {
            assert_eq!(altgr, "", "Ctrl+Alt is a shortcut elsewhere");
        }
    }

    /// On the form the rule is fed from the window's report of the modifiers
    /// only: a key the client's own table still thinks is down -- Windows'
    /// made-up Ctrl for AltGr, after the window regains focus -- blocks nothing.
    #[test]
    fn on_the_form_a_shortcut_is_judged_by_the_windows_report() {
        use winit::keyboard::ModifiersState;
        assert_eq!(typed_text("v", ModifiersState::empty(), true), "v");
        assert_eq!(typed_text("v", ModifiersState::CONTROL, true), "");
        assert_eq!(typed_text("v", ModifiersState::SUPER, true), "");
        let alt = typed_text("v", ModifiersState::ALT, true);
        if cfg!(target_os = "macos") {
            assert_eq!(alt, "v", "Option types");
        } else {
            assert_eq!(alt, "", "Alt+V is a shortcut");
        }
    }

    /// In the game, and so in its chat, every key types what the window says,
    /// whatever is held: holding Alt for the big radar, or Ctrl, while typing
    /// a line still types it, as it always has. Through the client's own input,
    /// as the chat reads it.
    #[test]
    fn in_the_game_every_key_types_as_before() {
        use crate::game::input::Bindings;
        use winit::keyboard::ModifiersState;
        for held in [
            ModifiersState::ALT,
            ModifiersState::CONTROL,
            ModifiersState::SUPER,
            ModifiersState::CONTROL | ModifiersState::ALT,
        ] {
            assert_eq!(typed_text("v", held, false), "v", "{held:?}");
            let mut input = InputState::new(Bindings::default());
            input.window_key(Some(KeyCode::AltLeft), "", true, false, false);
            input.window_key(
                Some(KeyCode::KeyV),
                typed_text("v", held, false),
                true,
                false,
                false,
            );
            let typed: Vec<char> = input.take_strokes().iter().filter_map(|s| s.text).collect();
            assert_eq!(typed, ['v'], "{held:?}");
        }
    }

    /// The window's report of the modifiers is what is kept.
    #[test]
    fn the_windows_modifier_report_is_kept() {
        use winit::keyboard::ModifiersState;
        let mut kept = ModifiersState::empty();
        note_modifiers(
            &mut kept,
            &WindowEvent::ModifiersChanged(ModifiersState::CONTROL.into()),
        );
        assert_eq!(kept, ModifiersState::CONTROL);
        note_modifiers(&mut kept, &WindowEvent::Focused(true));
        assert_eq!(kept, ModifiersState::CONTROL, "other events leave it");
        note_modifiers(
            &mut kept,
            &WindowEvent::ModifiersChanged(ModifiersState::empty().into()),
        );
        assert_eq!(kept, ModifiersState::empty());
    }

    /// A Play waiting for the store, a key the OS repeats walking the zone
    /// list, and the store answering for the old zone, all in one frame: the
    /// Play is dropped. Nothing goes to the new zone -- not the old zone's
    /// password, not the new zone's, not an empty one -- until Play is pressed
    /// again.
    #[test]
    fn a_waiting_play_is_dropped_when_the_zone_changes() {
        let gated = Arc::new(Gated::default());
        let _opens = OpensOnDrop(gated.clone());
        gated
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(gated.clone());
        f.idle(600);
        assert!(f.recall.looking());
        assert!(f.frame(&[enter()]).is_none(), "Play waits for the store");
        f.login.focus_zones();
        gated.open();
        std::thread::sleep(Duration::from_millis(100));
        let walked = f.frame(&[Stroke::press(KeyCode::ArrowDown).repeated(true)]);
        assert!(walked.is_none());
        assert_eq!(f.login.server, B);
        assert!(f.hold.is_none(), "the Play is dropped");
        f.wait_frames(60);
        assert_eq!(
            f.play(&[enter()]),
            (B.into(), SAVED.into()),
            "pressed again"
        );
    }

    /// A waiting Play, the zone moved under it by the mouse wheel between
    /// frames -- which is neither a key nor a click -- and walked back by a
    /// key the OS repeats in the next frame, after the store has filled the
    /// box for zone B. The Play is dropped: nothing goes to zone A until
    /// Play is pressed again.
    #[test]
    fn a_waiting_play_is_dropped_when_the_zone_moves_under_it() {
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(mem);
        f.walk_to_zone_b();
        f.until(|l| l.recalled.is_some());
        assert_eq!(f.login.password, SAVED);

        // Up to zone A and Enter in one frame: the password put in for zone
        // B leaves the box, and the Play waits for it to be put in again.
        let up = Stroke::press(KeyCode::ArrowUp);
        assert!(f.frame(&[up, enter()]).is_none());
        assert_eq!(f.login.server, A);
        assert!(f.hold.is_some(), "Play waits for the saved password");

        // The wheel, as the window's handler does it, between frames.
        f.browser.select(1);
        f.login.focus_zones();
        f.login.server = B.into();

        // The next frame: the store fills the box for zone B; the repeating
        // Up walks back to zone A.
        f.now += Duration::from_millis(400);
        let sent = f.frame(&[up.repeated(true)]);
        if let Some(Choice::Connect(o)) = &sent {
            panic!("sent {:?} to {}", o.password, o.server);
        }
        assert!(f.hold.is_none(), "the Play is dropped");
        for _ in 0..30 {
            if let Some(Choice::Connect(o)) = f.frame_and_wait(&[]) {
                panic!("sent {:?} to {}", o.password, o.server);
            }
        }
    }

    /// Unticking Remember while the store is still answering: the answer, when
    /// it comes, does not put the deleted password back or tick the box again.
    #[test]
    fn unticking_while_the_store_answers_is_final() {
        let gated = Arc::new(Gated::default());
        let _opens = OpensOnDrop(gated.clone());
        gated
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(gated.clone());
        f.login.remember = true;
        f.idle(600);
        assert!(f.recall.looking());
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(!f.login.remember);
        f.frame(&[]);
        gated.open();
        f.wait_frames(60);
        assert!(f.login.password.is_empty(), "not filled");
        assert!(!f.login.remember, "not ticked again");
    }

    /// Unticking in the frame just before the store would first be asked: the
    /// delete is queued first, the store is not asked, and nothing comes back.
    #[test]
    fn unticking_just_before_the_first_lookup_is_final() {
        let (mut f, mem) = Form::with_saved();
        f.login.remember = true;
        f.idle(384);
        assert!(!f.recall.looking(), "not asked yet");
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(!f.login.remember);
        f.wait_frames(60);
        assert!(f.login.password.is_empty(), "not filled");
        assert!(!f.login.remember, "not ticked again");
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            None
        );
    }

    /// Unticking and pressing Play in the same frame still deletes the saved
    /// password, though the screen does not run again once Play has gone.
    #[test]
    fn unticking_and_playing_in_one_frame_deletes() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        // Well after the store ticked it: an untick meant as one.
        f.idle(800);
        f.login.focus_on(Field::Remember);
        let choice = f.frame(&[Stroke::press(KeyCode::Space).typing(' '), enter()]);
        assert!(matches!(choice, Some(Choice::Connect(_))));
        let start = Instant::now();
        while mem
            .load(&account("Pilot").expect("a name"))
            .expect("read")
            .is_some()
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            None
        );
    }

    /// A key the OS repeats that types a letter takes back a waiting Play, as
    /// a fresh key does: the letter is not sent as the password.
    #[test]
    fn a_repeated_letter_takes_back_a_waiting_play() {
        let gated = Arc::new(Gated::default());
        let _opens = OpensOnDrop(gated.clone());
        gated
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(gated.clone());
        f.idle(600);
        assert!(f.frame(&[enter()]).is_none(), "Play waits for the store");
        assert!(f.frame(&[key('x').repeated(true)]).is_none());
        assert!(f.hold.is_none(), "taken back");
        gated.open();
        f.wait_frames(60);
        assert_eq!(f.login.password, "x", "typed, and not sent");
    }

    /// The saved password in the box, Remember ticked, and the player clears
    /// it -- one Backspace, a key then Backspace, or Backspace held. The box
    /// stays empty however long it stands; Enter on it sends nothing and asks
    /// for a password at once; and what the player then types is what goes.
    #[test]
    fn a_saved_password_the_player_clears_stays_cleared() {
        type Clear = fn(&mut Form);
        let ways: [(&str, Clear); 3] = [
            ("one Backspace", |f| {
                f.frame(&[backspace()]);
            }),
            ("a key, then Backspace", |f| {
                f.type_text("q");
                f.frame(&[backspace()]);
            }),
            ("Backspace held", |f| f.hold_backspace(40)),
        ];
        for (how, clear) in ways {
            let (mut f, _) = Form::with_saved();
            f.filled();
            assert!(f.login.remember, "{how}: ticked with it");
            clear(&mut f);
            assert!(f.login.password.is_empty(), "{how}: cleared");
            f.idle(3000);
            f.wait_frames(20);
            assert!(f.login.password.is_empty(), "{how}: and stays cleared");
            assert!(f.login.remember, "{how}: still ticked");
            assert_eq!(f.recall.answer_for(&f.login), Some(false), "{how}");

            assert!(f.frame(&[enter()]).is_none(), "{how}: Enter sends nothing");
            assert!(f.hold.is_none(), "{how}: nor waits for the store");
            assert_eq!(f.login.error.as_deref(), Some("Enter your password"));
            f.wait_frames(20);
            assert!(f.login.password.is_empty(), "{how}: still empty");

            f.type_text("typed-new");
            assert_eq!(f.play(&[enter()]), (A.into(), "typed-new".into()), "{how}");
        }
    }

    /// Zone A's box, cleared, after a moment for the store: still empty,
    /// nothing to wait for, and Enter sends nothing.
    fn stays_cleared(f: &mut Form, how: &str) {
        assert_eq!(f.login.server, A, "{how}");
        f.idle(2000);
        f.wait_frames(20);
        assert!(f.login.password.is_empty(), "{how}: stays cleared");
        assert_eq!(f.recall.answer_for(&f.login), Some(false), "{how}");
        assert!(f.frame(&[enter()]).is_none(), "{how}: Enter sends nothing");
        assert!(f.hold.is_none(), "{how}: nor waits for the store");
    }

    /// A cleared box stays cleared for that name on this form, in every zone:
    /// picking another zone, and coming back, or changing the name and
    /// changing it back, does not put the saved password back. Another name
    /// the player has not typed for is offered its own.
    #[test]
    fn a_cleared_box_stays_cleared_when_the_zone_or_name_changes_and_changes_back() {
        let (mut f, mem) = Form::with_saved();
        mem.save(&account("Other").expect("a name"), "OtherPw9")
            .expect("saved");
        f.filled();
        f.frame(&[backspace()]);
        f.idle(1000);
        assert!(f.login.password.is_empty());

        f.walk_to_zone_b();
        f.idle(2000);
        f.wait_frames(20);
        assert!(f.login.password.is_empty(), "nor at zone B, the same name");
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        stays_cleared(&mut f, "the zone changed and changed back");

        // And the same with the name: changed and changed back.
        f.login.name = "Other".into();
        f.until(|l| l.recalled.is_some());
        assert_eq!(f.login.password, "OtherPw9", "another name's own");
        f.login.name = "Pilot".into();
        stays_cleared(&mut f, "the name changed and changed back");

        // And again after both, and a while.
        f.walk_to_zone_b();
        f.idle(3000);
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        stays_cleared(&mut f, "much later");
    }

    /// Keys bunched into one frame -- Backspace in the name, Tab, Backspace
    /// in the password box -- wipe zone A's saved password while the form
    /// already names "Pilo". The box is the player's for "Pilot" all the
    /// same: with the name put back, the saved password is not.
    #[test]
    fn a_saved_password_wiped_as_the_name_changed_stays_wiped() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.login.focus_on(Field::Name);
        f.frame(&[backspace(), Stroke::press(KeyCode::Tab), backspace()]);
        assert_eq!(f.login.name, "Pilo");
        assert_eq!(f.login.focused(), Field::Password);
        assert!(f.login.password.is_empty(), "wiped");
        f.idle(1000);
        f.login.name = "Pilot".into();
        stays_cleared(&mut f, "the name put back");
    }

    /// The same, at a zone typed with an `@` in it: the name the wiped
    /// password belonged to is the name, not the part of the zone before
    /// its `@`.
    #[test]
    fn a_saved_password_wiped_as_the_name_changed_stays_wiped_at_a_zone_with_an_at() {
        let at = format!("x@{A}");
        let (mut f, _) = Form::with_saved();
        f.login.server.clone_from(&at);
        f.browser.zones = vec![zone("A", &at)];
        f.filled();
        f.login.focus_on(Field::Name);
        f.frame(&[backspace(), Stroke::press(KeyCode::Tab), backspace()]);
        assert_eq!(f.login.name, "Pilo");
        assert!(f.login.password.is_empty(), "wiped");
        assert!(
            f.login
                .typed_in
                .contains(&account("Pilot").expect("a name")),
            "{:?}",
            f.login.typed_in
        );
        f.idle(1000);
        f.login.name = "Pilot".into();
        f.idle(1000);
        remember::finish_pending(Duration::from_secs(2));
        f.idle(600);
        assert!(
            f.login.password.is_empty(),
            "the name put back: still cleared"
        );
    }

    /// A login that times out, or is refused as busy or as wrong, does not
    /// give a cleared box its saved password back: what came back in the
    /// box, cleared, stays cleared, the zone changed and changed back.
    #[test]
    fn a_cleared_box_stays_cleared_after_a_login_that_did_not_get_in() {
        use oss_proto::s2c::login_code;
        for refused in [
            None,
            Some(login_code::SERVER_BUSY),
            Some(login_code::BAD_PASSWORD),
        ] {
            let how = format!("refused: {refused:?}");
            let (mut f, _) = Form::with_saved();
            f.filled();
            f.frame(&[backspace()]);
            f.type_text("typed1");
            assert_eq!(f.play(&[enter()]), (A.into(), "typed1".into()));
            f.back(refused);
            f.hold_backspace(10);
            assert!(f.login.password.is_empty(), "{how}");
            f.walk_to_zone_b();
            f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
            stays_cleared(&mut f, &how);
        }
    }

    /// A login to that name and zone that gets in, with Remember ticked,
    /// opens a cleared box to the store again once the store has saved the
    /// password it got in with: the zone changed and changed back then
    /// offers that password.
    #[test]
    fn a_cleared_box_is_offered_the_saved_password_again_after_a_login_gets_in() {
        use oss_proto::s2c::login_code;
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.frame(&[backspace()]);
        f.type_text("typed1");
        assert_eq!(f.play(&[enter()]), (A.into(), "typed1".into()));
        let store = f.vault.store();
        if let Some(saved) = entered(
            &mut f.login,
            store.as_ref(),
            Some(login_code::OK),
            Some("Pilot"),
        ) {
            saved
                .recv_timeout(Duration::from_secs(5))
                .expect("the store saved it");
        }
        f.back(None);
        assert_eq!(f.login.password, "typed1", "back with what was sent");

        f.walk_to_zone_b();
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        f.frame(&[]);
        f.until(|l| l.recalled.is_some());
        assert_eq!(f.login.password, "typed1", "offered again");
        assert_eq!(f.login.password_source(), "saved, untouched");
    }

    /// Saves wait until the test lets them go; reads and deletes do not.
    #[derive(Default)]
    struct SlowSave {
        inner: MemoryStore,
        open: Mutex<bool>,
        opened: Condvar,
    }
    impl SlowSave {
        fn open(&self) {
            *self.open.lock().expect("gate") = true;
            self.opened.notify_all();
        }
    }
    impl PasswordStore for SlowSave {
        fn accounts(&self) -> Result<Vec<String>, StoreError> {
            self.inner.accounts()
        }
        fn save(&self, who: &str, password: &str) -> Result<(), StoreError> {
            let open = self.open.lock().expect("gate");
            let _ = self
                .opened
                .wait_timeout_while(open, Duration::from_secs(20), |open| !*open)
                .expect("gate");
            self.inner.save(who, password)
        }
        fn load(&self, who: &str) -> Result<Option<String>, StoreError> {
            self.inner.load(who)
        }
        fn forget(&self, who: &str) -> Result<(), StoreError> {
            self.inner.forget(who)
        }
    }
    /// Lets the saves go when the test ends, passing or failing.
    struct Opens(Arc<SlowSave>);
    impl Drop for Opens {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    /// The password that got in is still being saved when the player clears
    /// the box: that key makes the box theirs again, so the save that lands
    /// after it does not put the password back.
    #[test]
    fn a_box_cleared_before_the_save_lands_stays_cleared() {
        use oss_proto::s2c::login_code;
        let slow = Arc::new(SlowSave::default());
        let _opens = Opens(slow.clone());
        slow.inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(slow.clone());
        f.filled();
        f.frame(&[backspace()]);
        f.type_text("typed1");
        assert_eq!(f.play(&[enter()]), (A.into(), "typed1".into()));
        let store = f.vault.store();
        let saving = entered(
            &mut f.login,
            store.as_ref(),
            Some(login_code::OK),
            Some("Pilot"),
        )
        .expect("ticked and checked: being saved");
        f.back_at_once(None);
        f.frame(&[backspace()]);
        assert!(f.login.password.is_empty(), "cleared before the save");
        slow.open();
        saving
            .recv_timeout(Duration::from_secs(5))
            .expect("the store saved it");
        f.idle(600);
        f.walk_to_zone_b();
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        stays_cleared(&mut f, "cleared before the save landed");
    }

    /// A login gets in with Remember ticked, and the save is slow. Back on
    /// the form the player unticks Remember and ticks it again before the
    /// store catches up, which then saves and deletes, in that order. The
    /// box is not marked as holding the saved password, for there is none:
    /// a refusal of it as wrong asks for no second delete.
    #[test]
    fn an_untick_while_the_save_is_on_its_way_leaves_the_box_unmarked() {
        use oss_proto::s2c::login_code;
        let slow = Arc::new(SlowSave::default());
        let _opens = Opens(slow.clone());
        let mut f = Form::new(slow.clone());
        f.login.focus_on(Field::Password);
        f.type_text("typed1");
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(f.login.remember, "ticked by the player");
        assert_eq!(f.play(&[enter()]), (A.into(), "typed1".into()));
        let store = f.vault.store();
        let saving = entered(
            &mut f.login,
            store.as_ref(),
            Some(login_code::OK),
            Some("Pilot"),
        )
        .expect("ticked and checked: being saved");
        f.back_at_once(None);
        assert_eq!(f.login.password, "typed1");
        assert!(f.login.remember);
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(!f.login.remember, "unticked");
        f.frame(&[]);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(f.login.remember, "ticked again");
        slow.open();
        saving
            .recv_timeout(Duration::from_secs(5))
            .expect("the store saved it");
        remember::finish_pending(Duration::from_secs(2));
        f.idle(200);
        assert_eq!(
            slow.inner
                .load(&account("Pilot").expect("a name"))
                .expect("read"),
            None,
            "saved, then deleted"
        );
        assert!(!f.login.saved_in_box, "not marked as the saved password");
        assert_eq!(f.login.password, "typed1");
    }

    /// The saved password is out of date. The player clears it, changes the
    /// name and changes it back -- which takes off the Remember tick the
    /// store set for the name -- types the right one and gets in. With
    /// Remember unticked nothing is saved, so the box stays the player's:
    /// back from the game, the zone changed and changed back does not offer
    /// the old password, one Enter from a wrong try.
    #[test]
    fn a_login_that_saved_nothing_does_not_bring_back_a_cleared_password() {
        use oss_proto::s2c::login_code;
        let (mut f, mem) = Form::with_saved();
        f.filled();
        assert!(f.login.remember, "ticked with it");
        f.frame(&[backspace()]);
        assert!(f.login.password.is_empty());
        f.login.name = "Other".into();
        f.frame(&[]);
        f.idle(1000);
        f.login.name = "Pilot".into();
        f.idle(1000);
        assert!(f.login.password.is_empty(), "stays cleared");
        assert!(!f.login.remember, "the tick went with the name");

        f.login.focus_on(Field::Password);
        f.type_text("Right9");
        assert_eq!(f.play(&[enter()]), (A.into(), "Right9".into()));
        let store = f.vault.store();
        assert!(
            entered(
                &mut f.login,
                store.as_ref(),
                Some(login_code::OK),
                Some("Pilot"),
            )
            .is_none(),
            "unticked: nothing saved"
        );
        f.back(None);
        assert_eq!(f.login.password, "Right9", "back with what was sent");
        f.walk_to_zone_b();
        f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
        stays_cleared(&mut f, "after a login that saved nothing");
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "the old one is still saved, and not offered"
        );
    }

    /// A zone that lets the login in without checking the password -- one
    /// that keeps no scores, or shows the name with `^` -- proves nothing
    /// about it and saves nothing, so a cleared box stays the player's.
    #[test]
    fn an_unchecked_let_in_does_not_bring_back_a_cleared_password() {
        use oss_proto::s2c::login_code;
        for (code, shown) in [(login_code::NO_SCORES, "Pilot"), (login_code::OK, "^Pilot")] {
            let how = format!("code {code:#04x}, shown as {shown:?}");
            let (mut f, mem) = Form::with_saved();
            f.filled();
            f.frame(&[backspace()]);
            f.type_text("anything1");
            assert!(f.login.remember, "{how}: still ticked");
            assert_eq!(f.play(&[enter()]), (A.into(), "anything1".into()));
            let store = f.vault.store();
            assert!(
                entered(&mut f.login, store.as_ref(), Some(code), Some(shown)).is_none(),
                "{how}: nothing saved"
            );
            f.back(None);
            f.walk_to_zone_b();
            f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
            stays_cleared(&mut f, &how);
            assert_eq!(
                mem.load(&account("Pilot").expect("a name"))
                    .expect("read")
                    .as_deref(),
                Some(SAVED),
                "{how}"
            );
        }
    }

    /// The form back after a login that timed out, holding what was sent, and
    /// the player clears it: it stays cleared, as on the first form. The same
    /// with a password the player typed.
    #[test]
    fn a_box_cleared_after_the_form_comes_back_stays_cleared() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(None);
        assert_eq!(f.login.password, SAVED, "back with what was sent");
        f.frame(&[backspace()]);
        f.idle(3000);
        f.wait_frames(20);
        assert!(f.login.password.is_empty(), "stays cleared");
        assert!(f.frame(&[enter()]).is_none(), "and Enter sends nothing");

        let (mut f, _) = Form::with_saved();
        f.filled();
        f.frame(&[backspace()]);
        f.type_text("typed1");
        assert_eq!(f.play(&[enter()]), (A.into(), "typed1".into()));
        f.back(None);
        f.hold_backspace(10);
        f.idle(3000);
        f.wait_frames(20);
        assert!(
            f.login.password.is_empty(),
            "a typed one cleared stays so too"
        );
    }

    /// Cleared, the box never gets the saved password back behind the
    /// player's back, so Enter -- pressed at once, after a pause, or again
    /// and again -- never sends it. And the saved password sent untouched and
    /// refused as wrong is deleted however it came into the box: filled when
    /// the form opened, filled again when the zone was picked again, or back
    /// with the form after a login that timed out.
    #[test]
    fn a_cleared_box_never_sends_the_saved_password_and_a_refused_one_is_deleted() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.frame(&[backspace()]);
        for wait in [0, 100, 500, 1000, 3000] {
            f.idle(wait);
            match f.frame(&[enter()]) {
                Some(Choice::Connect(o)) => panic!("sent {:?} after {wait} ms", o.password),
                _ => assert!(f.login.password.is_empty(), "after {wait} ms"),
            }
        }

        type Fill = fn(&mut Form);
        let ways: [(&str, Fill); 3] = [
            ("filled as the form opened", |f| f.filled()),
            ("filled again as the zone was picked again", |f| {
                f.filled();
                f.idle(1000);
                f.walk_to_zone_b();
                f.frame(&[Stroke::press(KeyCode::ArrowUp)]);
                f.frame(&[]);
                f.filled();
            }),
            ("back with the form after a timeout", |f| {
                f.filled();
                assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
                f.back(None);
            }),
        ];
        for (how, fill) in ways {
            let (mut f, mem) = Form::with_saved();
            fill(&mut f);
            assert_eq!(f.login.password_source(), "saved, untouched", "{how}");
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()), "{how}");
            f.back(WRONG);
            f.frame(&[]);
            assert!(
                gone_from(&mem, &account("Pilot").expect("a name")),
                "{how}: deleted"
            );
        }
    }

    /// The log line at Play says where the password came from, and never
    /// what it is.
    #[test]
    fn where_the_password_came_from() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.login.password_source(), "saved, untouched");
        f.type_text("x");
        assert_eq!(f.login.password_source(), "typed");
        assert_eq!(f.play(&[enter()]), (A.into(), "x".into()));
        f.back(None);
        assert_eq!(f.login.password_source(), "typed", "back with the form");

        // Typed before the name was filled in.
        let mut f = Form::new(Arc::new(MemoryStore::default()));
        f.login.name.clear();
        f.type_text("early1");
        f.login.name = "Pilot".into();
        assert_eq!(f.login.password_source(), "typed");

        // Given on the command line.
        let mut base = Login::default().into_base();
        base.password = "FromCli1".into();
        base.name = "Pilot".into();
        base.server = A.into();
        let login = Login::load(None, None, Box::new(base));
        assert_eq!(login.password_source(), "from the command line");

        // Saved by an older build, longer than a login can carry.
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), &"x".repeat(40))
            .expect("saved");
        let mut f = Form::new(mem);
        f.until(|l| l.recalled.is_some());
        assert_eq!(f.login.password_source(), "saved, shortened to fit the box");
    }

    /// A key takes back a waiting Play: the store answering afterwards does
    /// not send what was typed in the meantime.
    #[test]
    fn a_key_takes_back_a_waiting_play() {
        let gated = Arc::new(Gated::default());
        let _opens = OpensOnDrop(gated.clone());
        gated
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(gated.clone());
        f.idle(600);
        assert!(f.frame(&[enter()]).is_none(), "Play waits for the store");
        f.type_text("x");
        gated.open();
        f.wait_frames(60);
        assert_eq!(f.login.password, "x", "typed, and not sent");
    }

    /// Clicks: a letter typed in the frame of a click on Play is sent with the
    /// rest, and a zone clicked in the list is offered the name's saved
    /// password again, for that zone.
    #[test]
    fn clicks_on_play_and_on_a_zone() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("ab");
        let choice = f.click(Spot::Play, &[key('c')]);
        match choice {
            Some(Choice::Connect(o)) => assert_eq!(o.password, "abc"),
            _ => panic!("Play should connect"),
        }

        let (mut f, _) = Form::with_saved();
        f.filled();
        assert!(f.click(Spot::Zone(1), &[]).is_none());
        assert_eq!(f.login.server, B);
        let mut choice = f.click(Spot::Play, &[]);
        let start = Instant::now();
        while choice.is_none() && start.elapsed() < Duration::from_secs(5) {
            choice = f.frame_and_wait(&[]);
        }
        match choice {
            Some(Choice::Connect(o)) => {
                assert_eq!((o.server.as_str(), o.password.as_str()), (B, SAVED));
            }
            _ => panic!("Play should connect"),
        }
    }

    /// The store's answer arriving while Backspace is held, and in the
    /// pause between clearing the box and typing: what goes is exactly what
    /// was typed.
    #[test]
    fn the_store_answering_mid_edit_changes_nothing_typed() {
        let gated = Arc::new(Gated::default());
        let _opens = OpensOnDrop(gated.clone());
        gated
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = Form::new(gated.clone());
        f.idle(600);
        assert!(f.recall.looking());
        f.type_text("x");
        f.frame(&[backspace()]);
        gated.open();
        // Backspace held until the answer is in: the store's one thread may
        // be finishing another test's work first.
        let start = Instant::now();
        while f.recall.looking() && start.elapsed() < Duration::from_secs(10) {
            f.frame_and_wait(&[backspace().repeated(true)]);
        }
        assert!(!f.recall.looking(), "answered while Backspace was held");
        assert!(f.login.password.is_empty());
        f.type_text("abc");
        assert_eq!(f.play(&[enter()]), (A.into(), "abc".into()));

        // A pause after clearing: the box stays as the player left it.
        let (mut f, _) = Form::with_saved();
        f.filled();
        f.type_text("x");
        f.frame(&[backspace()]);
        f.idle(600);
        assert!(f.login.password.is_empty(), "not back after a pause");
        f.type_text("abc");
        assert_eq!(f.play(&[enter()]), (A.into(), "abc".into()));
    }

    /// Typed over the saved password and let in: the new one is kept.
    /// Typed over and refused: the old one is still kept.
    #[test]
    fn what_is_kept_after_typing_over() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        f.type_text("NewOne7");
        assert_eq!(f.play(&[enter()]), (A.into(), "NewOne7".into()));
        // Refused: nothing is saved, and only a login the zone let in is.
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some(SAVED),
            "refused: nothing saved"
        );
        let store: Arc<dyn PasswordStore> = mem.clone();
        settle(&store, &f.login)
            .expect("ticked, so saved")
            .recv_timeout(Duration::from_secs(5))
            .expect("saved");
        assert_eq!(
            mem.load(&account("Pilot").expect("a name"))
                .expect("read")
                .as_deref(),
            Some("NewOne7"),
            "let in: the new one"
        );
    }

    /// Unticking Remember deletes the saved password, and the copy the form
    /// had does not bring it back.
    #[test]
    fn unticking_is_final() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        // Well after the store ticked it: an untick meant as one.
        f.idle(800);
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(!f.login.remember);
        f.frame(&[]);
        let start = Instant::now();
        while mem
            .load(&account("Pilot").expect("a name"))
            .expect("read")
            .is_some()
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            None
        );
        f.login.focus_on(Field::Password);
        f.frame(&[backspace()]);
        f.idle(2000);
        assert!(f.login.password.is_empty(), "not filled again");
    }

    /// The entries an older version kept for a name in each zone become the
    /// name's one saved password when the store is found, if they all hold
    /// the same password, and then go. The box fills with it at either zone.
    #[test]
    fn older_entries_that_agree_become_the_names_saved_password() {
        let mem = Arc::new(MemoryStore::default());
        mem.save(&format!("pilot@{A}"), SAVED).expect("saved");
        mem.save(&format!("pilot@{B}"), SAVED).expect("saved");
        let mut f = Form::new(mem.clone());
        f.filled();
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(
            mem.accounts().expect("listed"),
            vec![account("Pilot").expect("a name")]
        );
        f.walk_to_zone_b();
        f.frame(&[]);
        f.filled();
    }

    /// When they differ, none is adopted: the box stays empty, so the player
    /// types once, and the older entries are left until the name has a
    /// saved password of its own.
    #[test]
    fn older_entries_that_differ_fill_nothing() {
        let mem = Arc::new(MemoryStore::default());
        mem.save(&format!("pilot@{A}"), SAVED).expect("saved");
        mem.save(&format!("pilot@{B}"), "OtherPw9").expect("saved");
        let mut f = Form::new(mem.clone());
        f.wait_frames(80);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        assert!(f.login.password.is_empty());
        assert!(f.frame(&[enter()]).is_none(), "nothing to send");
        f.wait_frames(40);
        assert_eq!(
            mem.accounts().expect("listed"),
            vec![format!("pilot@{A}"), format!("pilot@{B}")]
        );
    }

    /// A store that refuses every delete while told to.
    #[derive(Default)]
    struct RefusesDeletes {
        inner: MemoryStore,
        refuse: std::sync::atomic::AtomicBool,
    }

    impl PasswordStore for RefusesDeletes {
        fn accounts(&self) -> Result<Vec<String>, StoreError> {
            self.inner.accounts()
        }
        fn save(&self, who: &str, password: &str) -> Result<(), StoreError> {
            self.inner.save(who, password)
        }
        fn load(&self, who: &str) -> Result<Option<String>, StoreError> {
            self.inner.load(who)
        }
        fn forget(&self, who: &str) -> Result<(), StoreError> {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                let locked = MemoryStore::default();
                locked.lock(true);
                return locked.forget(who);
            }
            self.inner.forget(who)
        }
    }

    /// The zone picked refuses the saved password as wrong, and the store
    /// will not delete it. The delete is owed: kept in `login.ini`, and at
    /// the next start the refused password is not offered, one Enter from a
    /// second wrong try, and the store is asked again. Once it deletes, the
    /// note in `login.ini` goes.
    #[test]
    fn a_delete_the_store_refused_is_owed_until_it_goes() {
        use std::sync::atomic::Ordering;
        let dir = std::env::temp_dir().join(format!("oss-client-owed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let ini = dir.join("login.ini");
        let _ = std::fs::remove_file(&ini);
        let store = Arc::new(RefusesDeletes::default());
        store
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        store.refuse.store(true, Ordering::SeqCst);
        let start_again = |store: &Arc<RefusesDeletes>| {
            let mut f = Form::new(store.clone());
            let loaded = Login::load(Some(&ini), None, Box::new(Login::default().into_base()));
            f.login.delete_owed = loaded.delete_owed;
            f.login.owed_at_start = loaded.owed_at_start;
            f.login.file = Some(ini.clone());
            f
        };
        let mut f = start_again(&store);
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        let said = f.login.error.clone().unwrap_or_default();
        assert!(said.contains("Couldn't delete"), "{said:?}");
        assert_eq!(f.login.delete_owed, vec![account("Pilot").expect("a name")]);
        let file = std::fs::read_to_string(&ini).expect("login.ini");
        assert!(file.contains("delete owed = pilot"), "{file:?}");

        // Started again, the store still refusing: asked again, and the
        // refused password is not offered.
        let mut f = start_again(&store);
        assert_eq!(f.login.delete_owed, vec![account("Pilot").expect("a name")]);
        f.wait_frames(60);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        assert!(f.login.password.is_empty(), "not offered while owed");
        // Another name and back, so the store is looked at again.
        f.login.name = "Other".into();
        f.wait_frames(40);
        f.login.name = "Pilot".into();
        f.wait_frames(60);
        assert!(f.login.password.is_empty(), "still not offered");
        assert!(f.frame(&[enter()]).is_none(), "nothing to send");
        f.wait_frames(40);
        assert!(
            std::fs::read_to_string(&ini)
                .expect("login.ini")
                .contains("delete owed")
        );

        // Started again, the store deleting now: the delete goes through
        // before any lookup, and the note goes.
        store.refuse.store(false, Ordering::SeqCst);
        let mut f = start_again(&store);
        f.wait_frames(5);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(60);
        assert_eq!(
            store
                .inner
                .load(&account("Pilot").expect("a name"))
                .expect("read"),
            None
        );
        assert!(f.login.delete_owed.is_empty());
        assert!(f.login.password.is_empty());
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(!file.contains("delete owed"), "{file:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A store that saves, reads and deletes, but cannot list what it holds:
    /// a delete of a name never finishes there, so it is always owed.
    #[derive(Default)]
    struct WillNotList {
        inner: MemoryStore,
    }

    impl PasswordStore for WillNotList {
        fn accounts(&self) -> Result<Vec<String>, StoreError> {
            let locked = MemoryStore::default();
            locked.lock(true);
            locked.accounts()
        }
        fn save(&self, who: &str, password: &str) -> Result<(), StoreError> {
            self.inner.save(who, password)
        }
        fn load(&self, who: &str) -> Result<Option<String>, StoreError> {
            self.inner.load(who)
        }
        fn forget(&self, who: &str) -> Result<(), StoreError> {
            self.inner.forget(who)
        }
    }

    /// The form at start, reading `ini` as `App` does.
    fn form_from_file(store: Arc<dyn PasswordStore>, ini: &std::path::Path) -> Form {
        let mut f = Form::new(store);
        let loaded = Login::load(Some(ini), None, Box::new(Login::default().into_base()));
        f.login.delete_owed = loaded.delete_owed;
        f.login.owed_at_start = loaded.owed_at_start;
        f.login.unread_at_start = loaded.unread_at_start;
        f.login.file = Some(ini.to_path_buf());
        f
    }

    /// A folder of its own for one test's `login.ini`.
    fn ini_for(test: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("oss-client-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let ini = dir.join("login.ini");
        let _ = std::fs::remove_file(&ini);
        (dir, ini)
    }

    /// The zone lets in a login with `typed` in the box and Remember ticked:
    /// the password is saved, as `App` does when the zone says so.
    fn let_in_typed(f: &mut Form, store: &Arc<dyn PasswordStore>, typed: &str) {
        f.login.focus_on(Field::Password);
        f.type_text(typed);
        f.login.remember = true;
        assert_eq!(f.play(&[enter()]), (A.into(), typed.into()));
        let saving = entered(
            &mut f.login,
            Some(store),
            Some(oss_proto::s2c::login_code::OK),
            Some("Pilot"),
        );
        assert!(saving.is_some(), "saved");
        remember::finish_pending(Duration::from_secs(2));
    }

    /// A delete owed for a name ends when a password is saved for it after a
    /// login gets in: the next start keeps and offers that password rather
    /// than deleting it. Once after a delete the store refused, and once on a
    /// store that cannot list, where a delete never finishes.
    #[test]
    fn a_password_saved_after_an_owed_delete_is_kept() {
        use std::sync::atomic::Ordering;
        let (dir, ini) = ini_for("owed-then-saved");
        let refusing = Arc::new(RefusesDeletes::default());
        refusing
            .inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        refusing.refuse.store(true, Ordering::SeqCst);
        let store: Arc<dyn PasswordStore> = refusing.clone();
        let mut f = form_from_file(store.clone(), &ini);
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        assert!(!f.login.delete_owed.is_empty(), "owed");
        let_in_typed(&mut f, &store, "Right9");
        f.wait_frames(5);
        assert!(f.login.delete_owed.is_empty(), "no longer owed");
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(!file.contains("delete owed"), "{file:?}");
        refusing.refuse.store(false, Ordering::SeqCst);
        let mut f = form_from_file(store.clone(), &ini);
        f.wait_frames(60);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        assert_eq!(f.login.password, "Right9", "kept, and offered");

        let (dir2, ini2) = ini_for("owed-no-list");
        let mem = Arc::new(WillNotList::default());
        mem.inner
            .save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let store: Arc<dyn PasswordStore> = mem.clone();
        let mut f = form_from_file(store.clone(), &ini2);
        f.filled();
        f.idle(800);
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(!f.login.remember, "unticked");
        f.frame(&[]);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        assert!(
            !f.login.delete_owed.is_empty(),
            "a delete that cannot list is owed"
        );
        let_in_typed(&mut f, &store, "Right9");
        let file = std::fs::read_to_string(&ini2).unwrap_or_default();
        assert!(!file.contains("delete owed"), "{file:?}");
        for _ in 0..2 {
            let mut f = form_from_file(store.clone(), &ini2);
            f.wait_frames(60);
            remember::finish_pending(Duration::from_secs(2));
            f.wait_frames(10);
            assert_eq!(f.login.password, "Right9", "kept at every start");
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// A delete owed from an earlier run, and a login that gets in before any
    /// form with a store has asked for it again: the owed delete goes first,
    /// and the password the login saved stays.
    #[test]
    fn an_owed_delete_goes_before_a_save_on_the_same_run() {
        let (dir, ini) = ini_for("owed-before-save");
        std::fs::write(&ini, "delete owed = pilot\n").expect("written");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let store: Arc<dyn PasswordStore> = mem.clone();
        let mut f = form_from_file(store.clone(), &ini);
        assert!(!f.login.delete_owed.is_empty(), "owed from before");
        // No frame yet: in at once with the password typed.
        f.login.password = "Right9".into();
        f.login.remember = true;
        let saving = entered(
            &mut f.login,
            Some(&store),
            Some(oss_proto::s2c::login_code::OK),
            Some("Pilot"),
        );
        assert!(saving.is_some());
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(20);
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            Some("Right9".into()),
            "the save, after the owed delete"
        );
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(!file.contains("delete owed"), "{file:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The saved password typed from memory and refused as wrong, where the
    /// store cannot check it: locked all run, no store this run, or an older
    /// entry holding it that will not go. Each is owed, and the next start
    /// deletes the name's saved password rather than offer it, one Enter from
    /// a second wrong try.
    #[test]
    fn a_refusal_the_store_could_not_check_is_owed() {
        use std::sync::atomic::Ordering;
        let next_start_offers_nothing = |store: Arc<dyn PasswordStore>, ini: &std::path::Path| {
            let mut f = form_from_file(store, ini);
            f.wait_frames(60);
            remember::finish_pending(Duration::from_secs(2));
            f.wait_frames(10);
            assert!(
                f.login.password.is_empty(),
                "the refused password is not offered"
            );
            assert!(f.login.delete_owed.is_empty(), "the delete went");
            let file = std::fs::read_to_string(ini).unwrap_or_default();
            assert!(!file.contains("delete owed"), "{file:?}");
        };
        let type_and_refuse = |f: &mut Form| {
            f.login.focus_on(Field::Password);
            f.type_text(SAVED);
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
            f.back(WRONG);
            remember::finish_pending(Duration::from_secs(2));
            f.wait_frames(5);
            assert!(!f.login.delete_owed.is_empty(), "owed");
        };

        // Locked all run.
        let (dir, ini) = ini_for("unchecked-locked");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        mem.lock(true);
        let mut f = form_from_file(mem.clone(), &ini);
        type_and_refuse(&mut f);
        mem.lock(false);
        next_start_offers_nothing(mem.clone(), &ini);
        assert_eq!(
            mem.load(&account("Pilot").expect("a name")).expect("read"),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);

        // No store this run.
        let (dir, ini) = ini_for("unchecked-none");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&account("Pilot").expect("a name"), SAVED)
            .expect("saved");
        let mut f = form_from_file(mem.clone(), &ini);
        f.vault = Vault::None;
        type_and_refuse(&mut f);
        next_start_offers_nothing(mem.clone(), &ini);
        let _ = std::fs::remove_dir_all(&dir);

        // Older entries holding it, which the store will not delete.
        let (dir, ini) = ini_for("unchecked-older");
        let store = Arc::new(RefusesDeletes::default());
        store
            .inner
            .save(&format!("pilot@{A}"), SAVED)
            .expect("saved");
        store
            .inner
            .save(&format!("pilot@{B}"), SAVED)
            .expect("saved");
        store.inner.lock(true);
        let mut f = form_from_file(store.clone(), &ini);
        remember::finish_pending(Duration::from_secs(2));
        store.inner.lock(false);
        store.refuse.store(true, Ordering::SeqCst);
        f.wait_frames(40);
        assert!(f.login.password.is_empty(), "nothing of its own to offer");
        type_and_refuse(&mut f);
        store.refuse.store(false, Ordering::SeqCst);
        next_start_offers_nothing(store.clone(), &ini);
        assert!(
            store.inner.accounts().expect("listed").is_empty(),
            "the older entries went"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A refusal's check the store never answers before the program ends --
    /// stuck on an unlock prompt, say, or the program killed -- is owed from
    /// the moment it is asked for: with the store stuck, `login.ini` already
    /// notes it. The program ends; the next start offers nothing and deletes
    /// the saved password. The same while the machine is still being asked
    /// whether it has a store at all.
    #[test]
    fn a_check_the_store_never_answers_is_owed() {
        let pilot = account("Pilot").expect("a name");
        let noted = |ini: &std::path::Path| {
            std::fs::read_to_string(ini)
                .unwrap_or_default()
                .contains("delete owed = pilot")
        };
        let next_start_deletes_it = |ini: &std::path::Path| {
            let mem = Arc::new(MemoryStore::default());
            mem.save(&pilot, SAVED).expect("saved");
            let mut f = form_from_file(mem.clone(), ini);
            f.wait_frames(60);
            remember::finish_pending(Duration::from_secs(2));
            f.wait_frames(10);
            assert!(
                f.login.password.is_empty(),
                "the refused password is not offered"
            );
            assert_eq!(mem.load(&pilot).expect("read"), None, "deleted");
            let file = std::fs::read_to_string(ini).unwrap_or_default();
            assert!(!file.contains("delete owed"), "{file:?}");
        };
        let type_and_refuse = |f: &mut Form| {
            f.login.focus_on(Field::Password);
            f.type_text(SAVED);
            assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
            f.back(WRONG);
        };

        // The store stuck: it never answers the lookup it is on, so the
        // check waits behind it.
        let (dir, ini) = ini_for("never-answers-stuck");
        let gated = Arc::new(Gated::default());
        gated.inner.save(&pilot, SAVED).expect("saved");
        let _opens = OpensOnDrop(gated.clone());
        let mut f = form_from_file(gated.clone(), &ini);
        f.idle(600);
        assert!(f.recall.looking(), "the store is on the lookup");
        type_and_refuse(&mut f);
        assert!(noted(&ini), "noted before the store answers");
        assert_eq!(f.login.delete_owed, vec![pilot.clone()]);
        // The program ends: what the store had not begun never runs.
        remember::abandon_pending();
        gated.open();
        remember::finish_pending(Duration::from_secs(2));
        assert!(noted(&ini), "still owed");
        next_start_deletes_it(&ini);
        let _ = std::fs::remove_dir_all(&dir);

        // Still asking whether there is a store, and never told.
        let (dir, ini) = ini_for("never-answers-asking");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        let mut f = form_from_file(mem.clone(), &ini);
        let (tx, rx) = std::sync::mpsc::channel::<Option<Arc<dyn PasswordStore>>>();
        f.vault = Vault::Asking(rx, Instant::now());
        type_and_refuse(&mut f);
        assert!(noted(&ini), "noted while asking whether there is a store");
        drop(tx);
        f.vault.wait(Duration::from_secs(2));
        hand_deletes_to_the_store(&mut f.login, None, &f.vault);
        remember::finish_pending(Duration::from_secs(2));
        assert!(noted(&ini), "still owed");
        assert_eq!(
            mem.load(&pilot).expect("read").as_deref(),
            Some(SAVED),
            "nothing was asked of the store"
        );
        next_start_deletes_it(&ini);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A typed password the zone refuses, where the name's saved password is
    /// another one: nothing is owed, even when the store cannot look at the
    /// older entries, and the next start offers the saved one. An older entry
    /// can never be adopted over the name's own, so a mistyped password does
    /// not cost the right one.
    #[test]
    fn a_mistyped_password_does_not_cost_the_saved_one() {
        let pilot = account("Pilot").expect("a name");
        let (dir, ini) = ini_for("mistyped");
        let store = Arc::new(WillNotList::default());
        store.inner.save(&pilot, SAVED).expect("saved");
        let mut f = form_from_file(store.clone(), &ini);
        f.filled();
        f.login.focus_on(Field::Password);
        f.type_text("Typo99");
        assert_eq!(f.play(&[enter()]), (A.into(), "Typo99".into()));
        f.back(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        assert!(f.login.delete_owed.is_empty(), "not owed");
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(!file.contains("delete owed"), "{file:?}");
        let mut f = form_from_file(store.clone(), &ini);
        f.filled();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A delete owed before a check, and the check finding nothing to delete:
    /// the saved password is refused untouched and the store will not delete
    /// it, so it is owed; then a mistyped password is refused, and its check
    /// finds the saved one is another. The note stays, and the next start
    /// deletes the refused saved password rather than offer it.
    #[test]
    fn a_check_that_finds_nothing_leaves_an_owed_delete_owed() {
        use std::sync::atomic::Ordering;
        let pilot = account("Pilot").expect("a name");
        let (dir, ini) = ini_for("owed-then-mistyped");
        let store = Arc::new(RefusesDeletes::default());
        store.inner.save(&pilot, SAVED).expect("saved");
        store.refuse.store(true, Ordering::SeqCst);
        let mut f = form_from_file(store.clone(), &ini);
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        assert_eq!(f.login.delete_owed, vec![pilot.clone()], "owed");
        f.login.focus_on(Field::Password);
        f.type_text("Typo99");
        assert_eq!(f.play(&[enter()]), (A.into(), "Typo99".into()));
        f.back(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        assert_eq!(f.login.delete_owed, vec![pilot.clone()], "still owed");
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(file.contains("delete owed = pilot"), "{file:?}");
        store.refuse.store(false, Ordering::SeqCst);
        let mut f = form_from_file(store.clone(), &ini);
        f.wait_frames(60);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        assert!(
            f.login.password.is_empty(),
            "the refused password is not offered"
        );
        assert_eq!(store.inner.load(&pilot).expect("read"), None, "deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Unticked and played: the delete goes through. The zone refuses the
    /// password before the form has run again to hear so, and the check finds
    /// nothing left to delete. Nothing is owed, and the next start deletes
    /// nothing.
    #[test]
    fn a_delete_that_went_through_is_not_owed_by_the_check_after_it() {
        let pilot = account("Pilot").expect("a name");
        let (dir, ini) = ini_for("gone-then-checked");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        let mut f = form_from_file(mem.clone(), &ini);
        f.filled();
        f.idle(800);
        f.login.focus_on(Field::Remember);
        let choice = f.frame(&[Stroke::press(KeyCode::Space).typing(' '), enter()]);
        assert!(matches!(choice, Some(Choice::Connect(_))));
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(mem.load(&pilot).expect("read"), None, "deleted");
        f.back_at_once(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        assert!(f.login.delete_owed.is_empty(), "{:?}", f.login.delete_owed);
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(!file.contains("delete owed"), "{file:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Unticked and played, and the delete under way when the zone refuses
    /// the password: the check waits behind it. The delete goes through, and
    /// the program ends before the check is begun. The check is owed, and the
    /// next start asks the store again.
    #[test]
    fn a_check_waiting_behind_a_delete_that_went_through_is_owed() {
        let pilot = account("Pilot").expect("a name");
        let (dir, ini) = ini_for("check-behind-delete");
        let gated = Arc::new(Gated {
            forgets_wait: true,
            ..Gated::default()
        });
        gated.inner.save(&pilot, SAVED).expect("saved");
        gated.open();
        let _opens = OpensOnDrop(gated.clone());
        let mut f = form_from_file(gated.clone(), &ini);
        f.filled();
        f.idle(800);
        gated.shut();
        f.login.focus_on(Field::Remember);
        let choice = f.frame(&[Stroke::press(KeyCode::Space).typing(' '), enter()]);
        assert!(matches!(choice, Some(Choice::Connect(_))));
        f.back_at_once(WRONG);
        gated.forget_under_way();
        // The program ends: the delete under way finishes, the check never
        // begins.
        remember::abandon_pending();
        gated.open();
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(gated.inner.load(&pilot).expect("read"), None, "deleted");
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(file.contains("delete owed = pilot"), "{file:?}");
        let mem = Arc::new(MemoryStore::default());
        let mut f = form_from_file(mem.clone(), &ini);
        f.wait_frames(60);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        let file = std::fs::read_to_string(&ini).unwrap_or_default();
        assert!(!file.contains("delete owed"), "{file:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The form at start with `login.ini` at `ini`, still asking whether
    /// the machine has a password store; the sender says.
    fn asking_from_file(
        store: Arc<dyn PasswordStore>,
        ini: &std::path::Path,
    ) -> (
        Form,
        std::sync::mpsc::Sender<Option<Arc<dyn PasswordStore>>>,
    ) {
        let mut f = form_from_file(store, ini);
        let (tx, rx) = std::sync::mpsc::channel();
        f.vault = Vault::Asking(rx, Instant::now() + Duration::from_secs(3600));
        (f, tx)
    }

    /// Types `typed` for the name on the form and plays; the zone refuses it
    /// as wrong.
    fn refused_typed(f: &mut Form, typed: &str) {
        f.login.focus_on(Field::Password);
        f.hold_backspace(crate::game::login::MAX_PASSWORD + 1);
        f.type_text(typed);
        assert_eq!(f.play(&[enter()]), (A.into(), typed.into()));
        f.back(WRONG);
    }

    /// The store is found at last, and has answered everything asked of it.
    fn store_found(
        f: &mut Form,
        tx: &std::sync::mpsc::Sender<Option<Arc<dyn PasswordStore>>>,
        store: Arc<dyn PasswordStore>,
    ) {
        tx.send(Some(store)).expect("sent");
        f.vault.wait(Duration::from_secs(2));
        f.wait_frames(5);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
    }

    fn owed_in(ini: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(ini)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix("delete owed = "))
            .map(str::to_string)
            .collect()
    }

    /// The next start with `mem` deletes Pilot's saved password before
    /// anything is looked up, and offers nothing.
    fn next_start_deletes_pilots(mem: &Arc<MemoryStore>, ini: &std::path::Path) {
        let pilot = account("Pilot").expect("a name");
        let mut f = form_from_file(mem.clone(), ini);
        f.wait_frames(60);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        assert!(f.login.password.is_empty(), "nothing offered");
        assert_eq!(mem.load(&pilot).expect("read"), None, "deleted");
        assert!(!owed_in(ini).contains(&pilot), "{:?}", owed_in(ini));
    }

    /// Passwords refused for two names while the machine is still being
    /// asked whether it has a store: the first is the one saved for the
    /// name, typed from memory. The second name's check takes the place of
    /// the first's, so the first is never checked: it stays owed, and the
    /// next start deletes it rather than offer a password a zone refused.
    #[test]
    fn a_check_replaced_by_another_names_is_owed() {
        let pilot = account("Pilot").expect("a name");
        let other = account("Other").expect("a name");
        let (dir, ini) = ini_for("check-replaced-name");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        let (mut f, tx) = asking_from_file(mem.clone(), &ini);
        refused_typed(&mut f, SAVED);
        assert_eq!(owed_in(&ini), vec![pilot.clone()]);
        f.login.focus_on(Field::Name);
        f.hold_backspace(8);
        f.type_text("Other");
        refused_typed(&mut f, "Typo2");
        assert_eq!(owed_in(&ini), vec![pilot.clone(), other.clone()]);
        store_found(&mut f, &tx, mem.clone());
        assert_eq!(f.login.delete_owed, vec![pilot.clone()]);
        assert_eq!(
            owed_in(&ini),
            vec![pilot.clone()],
            "Other's check found nothing"
        );
        assert_eq!(mem.load(&pilot).expect("read").as_deref(), Some(SAVED));
        next_start_deletes_pilots(&mem, &ini);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two passwords refused for one name while the machine is still being
    /// asked whether it has a store: the check waiting holds only the second.
    /// The first is never checked, so the name stays owed whatever the second
    /// one's check finds, unless that deletes the saved password. The same
    /// password refused twice is one check, and costs nothing.
    #[test]
    fn a_check_replaced_by_another_password_is_owed() {
        let pilot = account("Pilot").expect("a name");

        // The saved password first, then a typo: the typo's check finds the
        // saved one is another, and the name stays owed.
        let (dir, ini) = ini_for("check-replaced-password");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        let (mut f, tx) = asking_from_file(mem.clone(), &ini);
        refused_typed(&mut f, SAVED);
        refused_typed(&mut f, "Typo2");
        assert_eq!(owed_in(&ini), vec![pilot.clone()]);
        store_found(&mut f, &tx, mem.clone());
        assert_eq!(f.login.delete_owed, vec![pilot.clone()], "still owed");
        assert_eq!(owed_in(&ini), vec![pilot.clone()]);
        assert_eq!(mem.load(&pilot).expect("read").as_deref(), Some(SAVED));
        next_start_deletes_pilots(&mem, &ini);
        let _ = std::fs::remove_dir_all(&dir);

        // A typo, then the saved password: its check deletes it, and nothing
        // is owed.
        let (dir, ini) = ini_for("check-replaced-by-saved");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        let (mut f, tx) = asking_from_file(mem.clone(), &ini);
        refused_typed(&mut f, "Typo1");
        refused_typed(&mut f, SAVED);
        store_found(&mut f, &tx, mem.clone());
        assert_eq!(mem.load(&pilot).expect("read"), None, "deleted");
        assert!(f.login.delete_owed.is_empty(), "{:?}", f.login.delete_owed);
        assert!(owed_in(&ini).is_empty(), "{:?}", owed_in(&ini));
        let _ = std::fs::remove_dir_all(&dir);

        // The same typo twice: one check, which finds the saved password is
        // another. Nothing is owed, and the next start offers it.
        let (dir, ini) = ini_for("check-same-twice");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        let (mut f, tx) = asking_from_file(mem.clone(), &ini);
        refused_typed(&mut f, "Typo1");
        refused_typed(&mut f, "Typo1");
        store_found(&mut f, &tx, mem.clone());
        assert!(f.login.delete_owed.is_empty(), "{:?}", f.login.delete_owed);
        assert!(owed_in(&ini).is_empty(), "{:?}", owed_in(&ini));
        let mut f = form_from_file(mem.clone(), &ini);
        f.filled();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// New passwords given in the game for two names while the machine is
    /// still being asked whether it has a store: the second name's delete
    /// takes the place of the first's, so the first is never made. It stays
    /// owed, for the next start.
    #[test]
    fn a_delete_replaced_by_another_names_is_owed() {
        let pilot = account("Pilot").expect("a name");
        let other = account("Other").expect("a name");
        let (dir, ini) = ini_for("delete-replaced-name");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        mem.save(&other, "Invented34").expect("saved");
        let (mut f, tx) = asking_from_file(mem.clone(), &ini);
        f.login.password_changed();
        hand_deletes_to_the_store(&mut f.login, None, &f.vault);
        f.login.name = "Other".into();
        f.login.password_changed();
        hand_deletes_to_the_store(&mut f.login, None, &f.vault);
        assert_eq!(owed_in(&ini), vec![pilot.clone(), other.clone()]);
        tx.send(Some(mem.clone())).expect("sent");
        f.vault.wait(Duration::from_secs(2));
        hand_deletes_to_the_store(&mut f.login, None, &f.vault);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(5);
        assert_eq!(mem.load(&other).expect("read"), None, "Other's was made");
        assert_eq!(owed_in(&ini), vec![pilot.clone()], "Pilot's never was");
        assert_eq!(mem.load(&pilot).expect("read").as_deref(), Some(SAVED));
        next_start_deletes_pilots(&mem, &ini);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `login.ini` there at start and unreadable -- another program has it
    /// open without sharing it, say -- so whether a name is owed is not
    /// known: the store fills no box this run, a Play asks for the password
    /// at once, and nothing is deleted.
    #[test]
    fn an_unreadable_login_ini_offers_no_saved_password() {
        let pilot = account("Pilot").expect("a name");
        let (dir, ini) = ini_for("unreadable");
        // A folder where the file should be: there, and not readable.
        std::fs::create_dir_all(&ini).expect("dir");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        let mut f = form_from_file(mem.clone(), &ini);
        f.wait_frames(60);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        assert!(f.login.password.is_empty(), "nothing offered");
        assert!(f.frame(&[enter()]).is_none(), "nothing sent");
        assert_eq!(
            f.login.error.as_deref(),
            Some("Enter your password"),
            "asked for at once"
        );
        assert_eq!(mem.load(&pilot).expect("read").as_deref(), Some(SAVED));
        assert!(ini.is_dir(), "left as it is");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The start asks the store again for the deletes `login.ini` noted as
    /// owed when it was read, and only those: a note this run writes, for a
    /// typed password refused while the machine is still being asked whether
    /// it has a store, waits for its own check, which here finds the saved
    /// password is another one and keeps it.
    #[test]
    fn the_start_retries_only_the_notes_the_file_had() {
        let pilot = account("Pilot").expect("a name");
        let other = account("Other").expect("a name");
        let (dir, ini) = ini_for("retry-at-start");
        std::fs::write(
            &ini,
            "delete owed = pilot
",
        )
        .expect("written");
        let mem = Arc::new(MemoryStore::default());
        mem.save(&pilot, SAVED).expect("saved");
        mem.save(&other, "Invented34").expect("saved");
        let (mut f, tx) = asking_from_file(mem.clone(), &ini);
        f.login.focus_on(Field::Name);
        f.hold_backspace(8);
        f.type_text("Other");
        refused_typed(&mut f, "Typo2");
        assert_eq!(owed_in(&ini), vec![pilot.clone(), other.clone()]);
        store_found(&mut f, &tx, mem.clone());
        assert_eq!(mem.load(&pilot).expect("read"), None, "owed at start");
        assert_eq!(
            mem.load(&other).expect("read").as_deref(),
            Some("Invented34"),
            "noted this run, and its check found another"
        );
        assert!(f.login.delete_owed.is_empty(), "{:?}", f.login.delete_owed);
        assert!(owed_in(&ini).is_empty(), "{:?}", owed_in(&ini));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An untick noted as owed and then taken back -- the click meant the
    /// tick the store had just set -- is not owed: the saved password stays,
    /// and so does the tick.
    #[test]
    fn an_untick_taken_back_is_not_owed() {
        let (dir, ini) = ini_for("untick-taken-back");
        let (mut f, mem) = Form::with_saved();
        f.login.file = Some(ini.clone());
        f.login.remember = true;
        f.login.toggle_remember();
        f.login.note_deletes();
        assert_eq!(owed_in(&ini), vec![account("Pilot").expect("a name")]);
        assert!(f.login.take_back_forget());
        assert!(f.login.delete_owed.is_empty(), "{:?}", f.login.delete_owed);
        assert!(owed_in(&ini).is_empty(), "{:?}", owed_in(&ini));
        f.wait_frames(5);
        remember::finish_pending(Duration::from_secs(2));
        assert!(!gone_from(&mem, &account("Pilot").expect("a name")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Older entries that agree, and a store locked at start, so none is
    /// adopted. The store opens; the player types that password from memory,
    /// and the zone picked refuses it as wrong. The older entries holding it
    /// go, another name's stay, and the next start offers nothing.
    #[test]
    fn a_refused_password_is_not_adopted_back_from_older_entries() {
        let mem = Arc::new(MemoryStore::default());
        mem.save(&format!("pilot@{A}"), SAVED).expect("saved");
        mem.save(&format!("pilot@{B}"), SAVED).expect("saved");
        mem.save(&format!("other@{A}"), SAVED).expect("saved");
        mem.lock(true);
        let mut f = Form::new(mem.clone());
        remember::finish_pending(Duration::from_secs(2));
        mem.lock(false);
        f.wait_frames(40);
        assert!(f.login.password.is_empty(), "nothing of its own to offer");
        f.login.focus_on(Field::Password);
        f.type_text(SAVED);
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(mem.accounts().expect("listed"), vec![format!("other@{A}")]);
        let mut f = Form::new(mem.clone());
        f.wait_frames(60);
        remember::finish_pending(Duration::from_secs(2));
        f.wait_frames(10);
        assert!(f.login.password.is_empty(), "not adopted back");
    }

    /// Unticking Remember deletes the name's saved password and any entry an
    /// older version kept for the name, so that none can be adopted back.
    #[test]
    fn unticking_deletes_the_names_older_entries_too() {
        let (mut f, mem) = Form::with_saved();
        f.filled();
        remember::finish_pending(Duration::from_secs(2));
        mem.save(&format!("pilot@{B}"), "OtherPw9").expect("saved");
        mem.save(&format!("other@{B}"), "OtherPw9").expect("saved");
        f.idle(800);
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        assert!(!f.login.remember);
        f.frame(&[]);
        remember::finish_pending(Duration::from_secs(2));
        assert_eq!(
            mem.accounts().expect("listed"),
            vec![format!("other@{B}")],
            "another name's is kept"
        );
    }

    /// A Remember tick carried back with the form is for the name it was
    /// made for, whose one saved password serves every zone: another zone
    /// keeps it, another name takes it off, once, and a tick the player then
    /// sets for the new name stays.
    #[test]
    fn a_carried_tick_stays_with_its_name() {
        let (mut f, _) = Form::with_saved();
        f.filled();
        assert_eq!(f.play(&[enter()]), (A.into(), SAVED.into()));
        f.back(WRONG);
        assert!(f.login.remember);
        f.walk_to_zone_b();
        f.frame(&[]);
        assert!(f.login.remember, "the same name at zone B");
        f.login.name = "Other".into();
        f.frame(&[]);
        assert!(!f.login.remember, "not carried to another name");
        f.login.focus_on(Field::Remember);
        f.frame(&[Stroke::press(KeyCode::Space).typing(' ')]);
        f.idle(1000);
        assert!(f.login.remember, "the player's own tick stays");
    }
}

/// The adversarial, model-based test of the login path.
#[cfg(test)]
mod login_adversarial;
