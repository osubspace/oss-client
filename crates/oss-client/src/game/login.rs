//! The start-up screen's form: name, password, arena, zone address and ship.
//!
//! Continuum's start-up screen is one screen carrying the profile, the ship you will
//! fly, the zone list and the way through to options, so this is one part of ours
//! rather than a screen of its own; the zone list beside it is [`super::zones`] and
//! the two are drawn and driven together.
//!
//! Shown when the game starts without `--server` or `--sandbox`, and again when a
//! connection fails or you leave a game. Tab or Up/Down move between fields --
//! except on the ship, where Up and Down walk the rows of the ship grid and
//! reach spectator under it, and step out of the grid at either end.
//! Left/Right change the ship, Enter plays, F2 opens the options, F3 asks the
//! directories again, F5 flies the offline sandbox and Esc quits. The last zone, name,
//! arena and ship (never the password) are remembered in `login.ini` beside the
//! settings.
//!
//! The password is remembered only if the player ticks "Remember", and then only
//! in the operating system's own password store (see `oss-credstore`). The line
//! is not drawn at all on a machine with no such store.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use winit::keyboard::KeyCode;

use super::input::Stroke;
use super::online::ServerOptions;
use oss_session::{MAX_NAME, SPECTATOR, name_refusal};

pub const FILE_NAME: &str = "login.ini";
/// The `login.ini` key for a name whose saved password is owed a delete: the
/// store has been asked for one, or for a check, and has not done it yet, or
/// would not ([`Login::delete_owed`]).
const DELETE_OWED: &str = "delete owed";
/// Held while `login.ini` is read and written again: the form saves it, and
/// notes a delete before asking for it, on the screen's thread, and the
/// store's answer settles the note from the store's ([`mark_delete_owed`]).
static FILE_LOCK: Mutex<()> = Mutex::new(());
const MAX_FIELD: usize = 64;
/// The password box stops where the original client's password ends: it sends
/// at most 31 characters, one byte each, so a 32nd would never reach a zone.
pub(crate) const MAX_PASSWORD: usize = 31;

/// Said beside a refusal when the name or password has a character outside
/// plain English. Before 0.1.0-dev13 this client sent such characters as two
/// or more bytes; it now sends one, as real Continuum does, so a name made
/// with an older build may not match.
pub const OLDER_BUILD_HINT: &str = "If you created this name with an Open SubSpace version before 0.1.0-dev13, characters like \u{e9} or \u{a3} are now sent as real Continuum sends them; this name may need re-creating.";

/// Whether `text` has a character outside plain ASCII.
pub fn beyond_ascii(text: &str) -> bool {
    !text.is_ascii()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Password,
    /// "Remember password", a tickbox. On the form only when this machine has a
    /// password store to remember it in.
    Remember,
    Arena,
    Server,
    Ship,
    /// The zone list. It holds no text of its own: while it has the focus, Up and
    /// Down walk the list rather than moving between fields, and whichever zone is
    /// picked fills in [`Field::Server`].
    Zones,
}

/// Down the profile, then the ship, then across to the list, which is the order
/// Continuum's start-up screen reads in.
const FIELDS: [Field; 6] = [
    Field::Name,
    Field::Password,
    Field::Arena,
    Field::Server,
    Field::Ship,
    Field::Zones,
];

/// The same, with the Remember tickbox under the password.
const FIELDS_WITH_REMEMBER: [Field; 7] = [
    Field::Name,
    Field::Password,
    Field::Remember,
    Field::Arena,
    Field::Server,
    Field::Ship,
    Field::Zones,
];

impl Field {
    pub fn label(self) -> &'static str {
        match self {
            Field::Server => "Zone",
            Field::Name => "Name",
            Field::Password => "Password",
            Field::Remember => "Remember",
            Field::Arena => "Arena",
            Field::Ship => "Ship",
            Field::Zones => "Zones",
        }
    }
}

/// What the player chose.
#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    Connect(Box<ServerOptions>),
    Sandbox,
    /// Open the settings, which is what Continuum's `options` button does.
    Options,
    /// Ask the directory servers again.
    RefreshZones,
    Quit,
}

/// `Debug` is written out rather than derived so the password cannot be printed.
#[derive(Clone, PartialEq)]
pub struct Login {
    pub server: String,
    pub name: String,
    pub password: String,
    /// Empty = any public arena.
    pub arena: String,
    /// 0..=7, or [`SPECTATOR`].
    pub ship: u8,
    pub focus: usize,
    /// Shown under the form (a failed connection, a missing field).
    pub error: Option<String>,
    /// "Remember password" is ticked. Unticked to begin with: remembering a
    /// password is the player's choice.
    pub remember: bool,
    /// The name and zone ([`Login::place`]) the password in the box was put
    /// there for, by the store, or brought back with the form after a login
    /// with it, and not touched since. The first key typed into it replaces
    /// it, as a Windows password box tabbed into does; and if the name or
    /// zone changes, it is taken out again. A saved password, kept for the
    /// name alone, is then offered again for the name on the form.
    ///
    /// Kept here rather than in the screen's `Recall`, so that it comes back
    /// with the form after a login: what came back goes only where it went.
    pub recalled: Option<String>,
    /// The name [`Login::recalled`] was set for, kept beside it rather than
    /// read back out of it: a zone typed with an `@` in it would make that
    /// reading wrong ([`Login::recall_here`]).
    recalled_name: Option<String>,
    /// The account the store last put a saved password in the box for. Typing
    /// over it does not clear this: it is how a refused login knows the saved
    /// password had been offered for that account.
    pub offered: Option<String>,
    /// Accounts whose saved password this form no longer offers: a login was
    /// made after it had been offered, and did not get in. A box emptied for
    /// one of these stays empty.
    pub closed: Vec<String>,
    /// The account a Remember tick was set for by the store, or carried over
    /// from the last login. When the name or zone changes away from it the
    /// tick goes, once; a tick the player sets is the player's.
    pub remember_for: Option<String>,
    /// The box holds exactly the saved password the store put there for
    /// [`Login::recalled`]'s account, untouched. A wrong-password refusal of
    /// that password deletes it from the store: the zone has just proved it
    /// wrong -- changed in another client, say -- and kept, it would be offered
    /// again, one Enter from another wrong try.
    pub saved_in_box: bool,
    /// The box holds the saved password for [`Login::recalled`]'s account,
    /// untouched but cut to what a login carries: an older build kept up to 64
    /// characters. This client can never send more of it than that, so a
    /// wrong-password refusal of what it sent deletes it, as for
    /// [`Login::saved_in_box`].
    pub cut_in_box: bool,
    /// The name and zone ([`Login::place`]) the form named when a key last
    /// went into the password box, Backspace included. While the form still
    /// names them, what is in the box
    /// is the player's own ([`Login::password_source`]). A change of name or
    /// zone ends it ([`Recall::follow`]).
    ///
    /// [`Recall::follow`]: super::remember::Recall::follow
    pub typed_for: Option<String>,
    /// Names ([`Login::account`]) the player has put a key in the password
    /// box for on this form, Backspace included, in any zone. The store never
    /// fills the box for one of them again, however long it stands empty and
    /// however often the name or zone changes and changes back, as SubSpace's
    /// box was never filled again once its saved password had been put there
    /// at start. Only the store saying it has saved the password a login with
    /// that name got in with opens it again ([`Login::reopens_when_saved`]):
    /// what it offers then is that password. A login let in with Remember
    /// unticked, or by a zone that checked no password, saves nothing and
    /// opens nothing, so a saved password the player had cleared does not
    /// come back.
    pub typed_in: Vec<String>,
    /// The account a login that got in is being saved for, with Remember
    /// ticked. When the store says it has saved it
    /// ([`super::remember::read_news`]) the account comes off
    /// [`Login::typed_in`]. A key into the box for that account before then
    /// is the player's again, and cancels it.
    pub reopens_when_saved: Option<String>,
    /// The account a login that got in is being saved for, with Remember
    /// ticked: when the store says it has saved it, the box is marked as
    /// holding the saved password, if it still holds what was saved
    /// ([`super::remember::read_news`]). Anything that asks the store to
    /// delete that account's saved password first -- an untick, a refusal as
    /// wrong, a new password given in the game -- cancels it, so a save that
    /// lands just before the delete never labels the box as saved.
    pub labels_when_saved: Option<String>,
    /// Names whose saved password is owed a delete: an untick, a refusal as
    /// wrong, or a new password given in the game asked for one, or for a
    /// check of a typed password refused as wrong against the saved one, and
    /// the store has not done it. Each is noted here and in `login.ini`
    /// ([`mark_delete_owed`]) before the store is asked ([`Asked`]), so a
    /// store that never answers -- stuck on an unlock prompt, none found in
    /// time, or the program closed or killed first -- leaves it owed. The note
    /// goes when the delete goes through, when the check finds the saved
    /// password is another one, or none with no older entry holding the
    /// refused one, or when a password is saved for the name after a login
    /// with it gets in. While a name is here the store never fills its box,
    /// and the first form with a store, or the first login to get in, asks it
    /// to delete those the file had at start
    /// ([`super::remember::retry_owed`]). A refused password the store would
    /// not delete would otherwise be back in the box at the next start, one
    /// Enter from a second wrong try.
    pub delete_owed: Vec<String>,
    /// The names `login.ini` noted as owed when this form was read from it:
    /// the deletes the start asks for again. A note this run writes is for
    /// its own request, which settles it.
    pub owed_at_start: Vec<String>,
    /// The owed deletes have been asked for again on this run.
    pub owed_retried: bool,
    /// `login.ini` was there at start and could not be read, so its notes
    /// are not known: every name counts as owed this run, and the store
    /// fills no box ([`Login::is_owed`]). Nothing is deleted for it.
    pub unread_at_start: bool,
    /// The deletes and checks this form has asked the store for and not had
    /// an answer to yet.
    pub asked: Asked,
    /// `login.ini`, where [`Login::delete_owed`] is kept.
    pub file: Option<PathBuf>,
    /// The zone a password the command line put in the box was given with,
    /// while it is there untouched. With a name known it is also
    /// [`Login::recalled`]; with none -- a first run, say -- this is all that
    /// marks it as not typed: the first key replaces it, and picking another
    /// zone takes it out ([`Recall::follow`]), so it never goes to a zone it
    /// was not given for.
    ///
    /// [`Recall::follow`]: super::remember::Recall::follow
    pub given_for_zone: Option<String>,
    /// This machine has a password store, so the Remember line is on the form.
    vault: bool,
    /// The account whose saved password the player has just unticked, for the
    /// screen to delete at once.
    forget: Option<String>,
    /// An account, and the password the zone picked has just refused as wrong
    /// for it, typed rather than filled in by the store: the screen deletes the
    /// saved password if it is that same one (or begins with it, cut to fit
    /// the box), since the zone has just proved it wrong too. Typed quickly,
    /// before the store had looked, the saved password is often exactly what
    /// was typed; kept, the next start would offer it again.
    forget_if: Option<(String, String)>,
    /// The names [`Login::forget`] and [`Login::forget_if`] were noted as owed
    /// for ([`Login::note_deletes`]), once each, while they wait to be
    /// handed over.
    forget_noted: Option<String>,
    forget_if_noted: Option<String>,
    /// Everything the command line asked for that this form does not own.
    ///
    /// [`Self::submit`] lays its own five fields over this rather than building a
    /// [`ServerOptions`] from nothing, so an option added to that struct reaches
    /// the zone through this screen without anyone having to remember to carry it.
    /// That is the whole point: `--freq`, `--follow`, `--attach`, `--record` and
    /// `--new-user` were all silently dropped by the version that listed fields by
    /// hand, and a longer list would only have delayed the next one.
    base: Box<ServerOptions>,
}

/// Everything but the password, which prints as `<redacted>`. The `base` behind it
/// carries one too and redacts its own.
impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login")
            .field("server", &self.server)
            .field("name", &self.name)
            .field("password", &oss_proto::wire::Redacted)
            .field("arena", &self.arena)
            .field("ship", &self.ship)
            .field("focus", &self.focus)
            .field("error", &self.error)
            .field("remember", &self.remember)
            .field("recalled", &self.recalled)
            .field("offered", &self.offered)
            .field("closed", &self.closed)
            .field("remember_for", &self.remember_for)
            .field("saved_in_box", &self.saved_in_box)
            .field("cut_in_box", &self.cut_in_box)
            .field("typed_for", &self.typed_for)
            .field("typed_in", &self.typed_in)
            .field("reopens_when_saved", &self.reopens_when_saved)
            .field("labels_when_saved", &self.labels_when_saved)
            .field("delete_owed", &self.delete_owed)
            .field("unread_at_start", &self.unread_at_start)
            .field("given_for_zone", &self.given_for_zone)
            .field("vault", &self.vault)
            .field("forget", &self.forget)
            .field("forget_if", &self.forget_if.as_ref().map(|(who, _)| who))
            .field("base", &self.base)
            .finish()
    }
}

impl Default for Login {
    fn default() -> Self {
        Self {
            server: "127.0.0.1:5000".into(),
            name: String::new(),
            password: String::new(),
            arena: String::new(),
            // Spectator, which is what `--ship` documents for an online
            // default, what the `base` options eight lines below already use,
            // and what a real client sends on a first visit: you arrive
            // watching and pick a ship once you are in. This said 0, which is
            // Warbird, so a zone reached through this screen was asked to
            // spawn us straight into a ship.
            ship: SPECTATOR,
            focus: 0,
            error: None,
            remember: false,
            recalled: None,
            recalled_name: None,
            offered: None,
            closed: Vec::new(),
            remember_for: None,
            saved_in_box: false,
            cut_in_box: false,
            typed_for: None,
            typed_in: Vec::new(),
            reopens_when_saved: None,
            labels_when_saved: None,
            delete_owed: Vec::new(),
            owed_at_start: Vec::new(),
            owed_retried: false,
            unread_at_start: false,
            asked: Asked::default(),
            file: None,
            given_for_zone: None,
            vault: false,
            forget: None,
            forget_if: None,
            forget_noted: None,
            forget_if_noted: None,
            base: Box::new(ServerOptions {
                server: String::new(),
                name: String::new(),
                password: String::new(),
                arena: None,
                ship: oss_session::SPECTATOR,
                freq: None,
                follow: None,
                attach: None,
                record: None,
                security: Default::default(),
                known_servers: None,
                identities: None,
                machine_id_file: None,
                new_user: false,
            }),
        }
    }
}

impl Login {
    /// The form filled from `login.ini` (if any), a name from the settings, and
    /// whatever the command line asked for.
    pub fn load(path: Option<&Path>, name: Option<&str>, base: Box<ServerOptions>) -> Login {
        let mut l = Login {
            base,
            file: path.map(Path::to_path_buf),
            ..Default::default()
        };
        let text = {
            let _held = FILE_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            path.map(|p| (p, std::fs::read(p)))
        };
        let text = match text {
            None => None,
            Some((p, read)) => {
                let text = readable(p, read);
                // Its notes are not known: no name's saved password is
                // offered this run, and none is deleted for it.
                l.unread_at_start = text.is_none();
                text
            }
        };
        if let Some(text) = text {
            for line in text.lines() {
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                let v: String = v.trim().chars().take(MAX_FIELD).collect();
                match k.trim() {
                    "server" if !v.is_empty() => l.server = v,
                    "name" => l.name = v,
                    "arena" => l.arena = v,
                    // Same fallback as the default above: an unreadable
                    // `ship` in the file must not quietly mean Warbird.
                    "ship" => l.ship = parse_ship(&v).unwrap_or(SPECTATOR),
                    DELETE_OWED => {
                        if let Some(who) = oss_credstore::account(&v)
                            && !l.delete_owed.contains(&who)
                        {
                            l.delete_owed.push(who.clone());
                            l.owed_at_start.push(who);
                        }
                    }
                    _ => {}
                }
            }
        }
        if l.name.is_empty()
            && let Some(n) = name
        {
            l.name = n.chars().take(MAX_FIELD).collect();
        }
        // What the command line gave wins over what was remembered. The ship is
        // left alone: the parser cannot tell `--ship spec` from no `--ship` at all,
        // so overlaying it would quietly discard a remembered choice.
        let field = |s: &str| -> Option<String> {
            (!s.is_empty()).then(|| s.chars().take(MAX_FIELD).collect())
        };
        if let Some(v) = field(&l.base.server) {
            l.server = v;
        }
        if let Some(v) = field(&l.base.name) {
            l.name = v;
        }
        if let Some(v) = field(&l.base.password) {
            l.password = v.chars().take(MAX_PASSWORD).collect();
        }
        if let Some(v) = l.base.arena.as_deref().and_then(field) {
            l.arena = v;
        }
        // A password the command line gave is in the box as stars, like a
        // saved one: the first key typed replaces it rather than adding to it.
        if !l.password.is_empty() {
            l.recall_here();
            l.given_for_zone = Some(l.server.clone());
        }
        // Start where there's something to type.
        l.focus = usize::from(!l.name.is_empty());
        l
    }

    /// The form exactly as a straight-in `--server` start would have connected:
    /// its zone, name, arena and ship, and nothing kept in `login.ini` from the
    /// last time the form was used.
    ///
    /// [`Login::load`] lays the command line over `login.ini`, which is right for
    /// a form the player fills in but not for one the command line opened: Enter
    /// on it goes where a `--password` start would have gone, not to an arena
    /// typed last time for another zone.
    pub fn as_command_line(&mut self, z: &ServerOptions) {
        self.server = z.server.chars().take(MAX_FIELD).collect();
        self.name = z.name.chars().take(MAX_FIELD).collect();
        self.arena = z
            .arena
            .as_deref()
            .unwrap_or("")
            .chars()
            .take(MAX_FIELD)
            .collect();
        self.ship = z.ship;
        self.focus = usize::from(!self.name.is_empty());
    }

    /// Remembers everything but the password. The deletes the file says
    /// are owed ([`Login::delete_owed`]) are kept as the file has them: the
    /// notes are written and settled one by one ([`mark_delete_owed`]), not
    /// from the form's list. A file that cannot be read is left as it is,
    /// rather than written again without its notes.
    pub fn save(&self, path: &Path) {
        let _held = FILE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(old) = read_file(path) else {
            return;
        };
        let mut text = format!(
            "server = {}\nname = {}\narena = {}\nship = {}\n",
            self.server,
            self.name,
            self.arena,
            ship_name(self.ship)
        );
        for line in old.lines().filter(|l| is_owed_line(l)) {
            text.push_str(line);
            text.push('\n');
        }
        write_file(path, &text);
    }

    /// The empty set of command-line options, for a run that had none.
    pub fn into_base(self) -> ServerOptions {
        *self.base
    }

    /// Puts the cursor on the zone list (`--zones`).
    pub fn focus_zones(&mut self) {
        self.focus = self.fields().len() - 1;
    }

    /// Puts the cursor on a field outright, as a click on it does.
    ///
    /// The pointer and the keyboard reach the same focus model, so clicking a
    /// field leaves the screen in a state tabbing could also have reached --
    /// which is what keeps "the tabbing does work well enough" true after the
    /// pointer arrives.
    pub fn focus_on(&mut self, field: Field) {
        if let Some(i) = self.fields().iter().position(|f| *f == field) {
            self.focus = i;
        }
    }

    /// How many ships are drawn across the grid on the start-up screen.
    ///
    /// Up and Down move by this much, so the keyboard walks the same shape the
    /// eye sees. The drawing code lays the eight out in this many columns and
    /// takes the number from here, so the two cannot drift apart.
    pub const SHIP_COLUMNS: u8 = 4;

    /// One row up or down the ship grid.
    ///
    /// The grid is [`Login::SHIP_COLUMNS`] ships across, two rows of them, with
    /// spectator on a row of its own underneath -- which is how the screen draws
    /// it, so Up and Down walking it is the keyboard following the picture.
    ///
    /// Returns `false` when there is no row that way, which is above the first
    /// row of ships and below spectator. The caller then leaves the field
    /// entirely, so the grid can always be stepped out of and Tab keeps working
    /// exactly as it did.
    fn step_ship_row(&mut self, down: bool) -> bool {
        let cols = Self::SHIP_COLUMNS;
        // Spectator is the last row, and the left-hand end of the bottom row of
        // ships is what is directly above it.
        if self.ship == SPECTATOR {
            if down {
                return false;
            }
            self.ship = cols;
            return true;
        }
        if down {
            self.ship = if self.ship + cols < 8 {
                self.ship + cols
            } else {
                SPECTATOR
            };
            true
        } else if self.ship >= cols {
            self.ship -= cols;
            true
        } else {
            false
        }
    }

    /// Plays, as Enter does: the `play` hot spot's way in.
    ///
    /// Shares [`Login::submit`] rather than repeating it, so the pointer cannot
    /// connect with options the keyboard would have refused, and the field
    /// checks (an address with no port, an empty name) happen either way.
    pub fn play(&mut self) -> Option<Choice> {
        self.submit()
    }

    pub fn focused(&self) -> Field {
        let fields = self.fields();
        fields[self.focus % fields.len()]
    }

    /// The text shown for `field` (password masked).
    pub fn value(&self, field: Field) -> String {
        match field {
            Field::Server => self.server.clone(),
            Field::Name => self.name.clone(),
            Field::Password => "*".repeat(self.password.chars().count()),
            Field::Remember if self.remember => "[x] password".into(),
            Field::Remember => "[ ] password".into(),
            Field::Arena if self.arena.is_empty() => "(any public arena)".into(),
            Field::Arena => self.arena.clone(),
            Field::Ship => ship_name(self.ship),
            Field::Zones => String::new(),
        }
    }

    /// The form's lines, in order: with the Remember line only where there is a
    /// password store.
    pub fn fields(&self) -> &'static [Field] {
        if self.vault {
            &FIELDS_WITH_REMEMBER
        } else {
            &FIELDS
        }
    }

    /// Whether this machine has a password store, which the screen learns a
    /// moment after it opens. The cursor stays on the line it was on, though
    /// the lines under the password move down one when the Remember line
    /// appears.
    pub fn set_vault(&mut self, vault: bool) {
        if vault == self.vault {
            return;
        }
        let on = self.focused();
        self.vault = vault;
        if !vault {
            self.remember = false;
        }
        // Remember has no place on a form without a store: the line above it.
        self.focus_on(if on == Field::Remember {
            Field::Password
        } else {
            on
        });
    }

    /// Ticks or unticks Remember. Unticking asks for the saved password to be
    /// deleted at once, which [`Login::take_forget`] hands to the screen.
    pub fn toggle_remember(&mut self) {
        if !self.vault {
            return;
        }
        self.remember = !self.remember;
        // The player's own choice from here on, whatever set it before.
        self.remember_for = None;
        if !self.remember {
            // Deleted now, so what is in the box is no longer the saved
            // password: a later refusal has nothing saved to delete.
            self.saved_in_box = false;
            self.cut_in_box = false;
            if let Some(who) = oss_credstore::account(&self.name) {
                self.deleting(&who);
                self.ask_forget(who);
            }
        }
    }

    /// The store's entry for the name on the form, once a zone is picked
    /// too: one saved password for each name, used for whichever zone is
    /// picked, as the original clients keep one. What the form keeps for a
    /// name -- a box the player cleared, a refusal, the Remember tick the
    /// store set -- is kept by this.
    pub fn account(&self) -> Option<String> {
        if !self.server.contains(':') {
            return None;
        }
        oss_credstore::account(&self.name)
    }

    /// What is in the box belongs to the name and zone on the form now
    /// ([`Login::recalled`]), and to the name ([`Login::recalled_name`]).
    pub fn recall_here(&mut self) {
        self.recalled = self.place();
        self.recalled_name = self.account();
    }

    /// The name and zone together, `name@host:port`: what a password put in
    /// the box belongs to ([`Login::recalled`], [`Login::typed_for`]). Only
    /// ever compared whole: a zone may have an `@` in it.
    pub fn place(&self) -> Option<String> {
        let name = self.name.trim().to_lowercase();
        (!name.is_empty() && self.server.contains(':'))
            .then(|| format!("{name}@{}", self.server.trim()))
    }

    /// Where the password in the box came from, for the log line at Play:
    /// never the password, nor how long it is.
    ///
    /// * `saved, untouched` -- exactly the saved one the store put there; a
    ///   wrong-password refusal of it deletes it.
    /// * `typed` -- a key has gone into the box for this name and zone, or
    ///   it was typed before they were filled in.
    /// * `saved, shortened to fit the box` -- the saved one, longer than a
    ///   login can carry (from an older build), so cut; deleted on a refusal
    ///   like an untouched one.
    /// * `from the command line` -- given with `--password`, untouched.
    pub fn password_source(&self) -> &'static str {
        let here = self.place();
        if self.saved_in_box {
            "saved, untouched"
        } else if here.is_some() && self.typed_for == here {
            "typed"
        } else if self.cut_in_box {
            "saved, shortened to fit the box"
        } else if (here.is_some() && self.recalled == here) || self.given_for_zone.is_some() {
            "from the command line"
        } else {
            "typed"
        }
    }

    /// The form coming back after a login made from it, refused, cancelled,
    /// timed out or after the game; `wrong_password` when the zone refused it
    /// as a wrong password.
    ///
    /// Refused as a wrong password, the box is emptied and says so: that
    /// password can never go again unchanged, a second strike towards the
    /// zone's lock-out. The account is closed to the store on this form, so
    /// the saved password is not offered in its place -- it may be the very
    /// password just refused, typed before the store had looked -- and if
    /// what was refused was the saved password itself, untouched, it is
    /// deleted from the store; if it was typed, the saved one is deleted only
    /// if it is the same password. A timeout, a cancel or a lost
    /// connection says nothing about the password: what was sent comes back
    /// in the box like a saved one -- the first key replaces it, and it goes
    /// if the name or zone changes -- and the saved password is offered again,
    /// unless the player has typed or deleted in the box for that name and
    /// zone ([`Login::typed_in`]).
    /// A Remember tick carried back with the form belongs to the account it
    /// was made for, not to the next one.
    ///
    /// `picked_zone` is false when the refusal came from a server the zone
    /// redirected the connection to. The box empties all the same and the
    /// saved password is not offered again on this form -- Play would only
    /// send it there once more -- but it is not deleted: that server's
    /// refusal says nothing about the zone the player picked.
    pub fn came_back(&mut self, wrong_password: bool, picked_zone: bool) {
        let who = self.account();
        // What was sent is now tied to the account it went to, below.
        self.given_for_zone = None;
        if wrong_password {
            // The saved password, untouched -- whole, or cut to fit the box.
            let saved_in_box =
                std::mem::take(&mut self.saved_in_box) | std::mem::take(&mut self.cut_in_box);
            if let Some(who) = &who {
                if !self.closed.contains(who) {
                    self.closed.push(who.clone());
                }
                self.deleting(who);
                if picked_zone && saved_in_box {
                    self.ask_forget(who.clone());
                } else if picked_zone && !self.password.is_empty() {
                    self.ask_forget_if(who.clone(), self.password.clone());
                }
            }
            let hint = beyond_ascii(&self.name) || beyond_ascii(&self.password);
            self.password.clear();
            self.recalled = None;
            self.focus_on(Field::Password);
            let said = match self.error.take() {
                Some(said) if said.starts_with("Wrong password") => said,
                Some(said) => format!("Wrong password. {said}"),
                None => "Wrong password".into(),
            };
            self.error = Some(if hint {
                format!("{said} {OLDER_BUILD_HINT}")
            } else {
                said
            });
        } else if !self.password.is_empty() {
            self.recall_here();
        }
        self.remember_for = if self.remember { who } else { None };
    }

    /// The zone let a login made from this form in: an account closed by a
    /// wrong-password refusal is open to the store's offer again. A box the
    /// player cleared is not: that waits for the store to save the password
    /// that got in ([`Login::reopens_when_saved`]), which it does only with
    /// Remember ticked and the password checked.
    pub fn accepted(&mut self) {
        if let Some(who) = self.account() {
            self.closed.retain(|c| *c != who);
        }
    }

    /// The store has saved a password for `who`, as a login that got in
    /// asked: if that is the save this form is waiting on, the account
    /// comes off [`Login::typed_in`] and the store may offer it again.
    pub fn saved(&mut self, who: &str) {
        if self.reopens_when_saved.as_deref() == Some(who) {
            self.reopens_when_saved = None;
            self.typed_in.retain(|c| c != who);
        }
    }

    /// `who` is the player's box from now on: the store does not fill it
    /// for that account on this form, and a save still on its way for it
    /// no longer opens it.
    fn typed_in_for(&mut self, who: &str) {
        if !self.typed_in.iter().any(|c| c == who) {
            self.typed_in.push(who.to_string());
        }
        if self.reopens_when_saved.as_deref() == Some(who) {
            self.reopens_when_saved = None;
        }
    }

    /// Whether the Remember line is on the form, which is whether this machine
    /// has a password store.
    pub fn vault_shown(&self) -> bool {
        self.vault
    }

    /// The player has given the zone a new password from the game: the one
    /// in the box, and the one saved for this name, are no longer right.
    /// The box empties, and the saved one is to be deleted.
    pub fn password_changed(&mut self) {
        self.password.clear();
        self.recalled = None;
        self.saved_in_box = false;
        self.cut_in_box = false;
        self.given_for_zone = None;
        if let Some(who) = self.account() {
            self.deleting(&who);
            self.ask_forget(who);
        }
    }

    /// The store is about to be asked to delete `who`'s saved password, or
    /// may be: a save for it still on its way must not label the box as
    /// holding the saved password ([`Login::labels_when_saved`]).
    fn deleting(&mut self, who: &str) {
        if self.labels_when_saved.as_deref() == Some(who) {
            self.labels_when_saved = None;
        }
    }

    /// Asks for `who`'s saved password to be deleted, in place of any delete
    /// still waiting to be handed over: one for another name is never made,
    /// so it stays owed ([`Login::keep_owed`]).
    fn ask_forget(&mut self, who: String) {
        if let Some(old) = self.forget.take()
            && old != who
        {
            let noted = self.forget_noted.take_if(|n| *n == old).is_some();
            self.keep_owed(&old, noted);
        }
        self.forget = Some(who);
    }

    /// Asks for `who`'s saved password to be checked against `refused`, in
    /// place of any check still waiting to be handed over. One for another
    /// name, or for this name with another password, is never made, so it
    /// stays owed ([`Login::keep_owed`]); the same check again changes
    /// nothing.
    fn ask_forget_if(&mut self, who: String, refused: String) {
        if let Some((old, was)) = self.forget_if.take()
            && (old != who || was != refused)
        {
            let noted = self.forget_if_noted.take_if(|n| *n == old).is_some();
            self.keep_owed(&old, noted);
        }
        self.forget_if = Some((who, refused));
    }

    /// A delete or check of `who`'s saved password, waiting to be handed
    /// over, has been replaced by another and will never be made: the name
    /// stays owed, here and in `login.ini`, as if the store had failed it.
    /// `noted`: it was noted ([`Login::note_deletes`]), and so counted open.
    fn keep_owed(&mut self, who: &str, noted: bool) {
        if !self.delete_owed.iter().any(|w| w == who) {
            self.delete_owed.push(who.to_string());
        }
        self.asked
            .settle(self.file.as_deref(), who, noted, Settled::Failed);
    }

    /// The delete of `who`'s saved password, noted and never handed over,
    /// has been taken back ([`Login::take_back_forget`]): its note goes as if
    /// the store had found nothing to delete, so it stays only if the name
    /// was owed before, or another delete or check of it is still open.
    fn put_aside(&mut self, who: &str) {
        let owed = self
            .asked
            .settle(self.file.as_deref(), who, true, Settled::Clean);
        if owed == Some(false) {
            self.delete_owed.retain(|w| w != who);
        }
    }

    /// Takes back the delete waiting to be handed over, if there is one, and
    /// puts aside its note if it was noted ([`Login::put_aside`]).
    pub fn take_back_forget(&mut self) -> bool {
        if let Some(old) = self.forget_noted.take() {
            self.put_aside(&old);
        }
        self.forget.take().is_some()
    }

    /// The account whose saved password should be deleted now, once.
    pub fn take_forget(&mut self) -> Option<String> {
        self.forget_noted = None;
        self.forget.take()
    }

    /// The account whose saved password should be deleted now, once, if it is
    /// the password given with it: one the zone picked has just refused.
    pub fn take_forget_if(&mut self) -> Option<(String, String)> {
        self.forget_if_noted = None;
        self.forget_if.take()
    }

    /// Notes the delete, or the check, waiting to be handed to the store as
    /// owed, here and in `login.ini`, before the store is asked: once each,
    /// whether or not there is a store yet ([`Login::delete_owed`]). Its
    /// answer settles the note ([`Asked::settle`]); a store that never
    /// answers leaves it.
    pub fn note_deletes(&mut self) {
        if let Some(who) = self.forget.clone()
            && self.forget_noted.as_ref() != Some(&who)
        {
            self.open_delete(&who);
            self.forget_noted = Some(who);
        }
        if let Some((who, _)) = self.forget_if.clone()
            && self.forget_if_noted.as_ref() != Some(&who)
        {
            self.open_delete(&who);
            self.forget_if_noted = Some(who);
        }
    }

    fn open_delete(&mut self, who: &str) {
        let owed = self.delete_owed.iter().any(|w| w == who);
        self.asked.open(self.file.as_deref(), who, owed);
        if !owed {
            self.delete_owed.push(who.to_string());
        }
    }

    /// A delete of `who`'s saved password, noted ([`Login::note_deletes`]),
    /// with no password store this run to ask: it stays owed, here and in
    /// `login.ini`, for the first start with one ([`Login::delete_owed`]).
    pub fn owe_delete(&mut self, who: &str) {
        if !self.delete_owed.iter().any(|w| w == who) {
            self.delete_owed.push(who.to_string());
        }
        self.asked
            .settle(self.file.as_deref(), who, true, Settled::Failed);
    }

    /// Whether `who`'s saved password is owed a delete, so the store must
    /// not fill the box with it ([`Login::delete_owed`]): every name is,
    /// while `login.ini` could not be read ([`Login::unread_at_start`]).
    pub fn is_owed(&self, who: &str) -> bool {
        self.unread_at_start || self.delete_owed.iter().any(|w| w == who)
    }

    fn text_mut(&mut self) -> Option<&mut String> {
        match self.focused() {
            Field::Server => Some(&mut self.server),
            Field::Name => Some(&mut self.name),
            Field::Password => Some(&mut self.password),
            Field::Arena => Some(&mut self.arena),
            Field::Remember | Field::Ship | Field::Zones => None,
        }
    }

    /// Applies one frame of keystrokes.
    ///
    /// One pass in arrival order, because a keystroke is one thing: typing `ab`,
    /// backspacing and typing `c` leaves `ac`, which it cannot if the characters
    /// are all applied before the keys.
    ///
    /// A key held down repeats, and the form takes the repeats for the keys a
    /// person holds on purpose — Backspace to clear a field, Tab and the arrows
    /// to move through it. Enter, Escape and the function keys act once however
    /// long they are held.
    pub fn input(&mut self, strokes: &[Stroke], shift: bool) -> Option<Choice> {
        for stroke in strokes {
            let count = self.fields().len();
            // While the list has the focus it owns Up and Down, so they walk
            // zones instead of moving on to the next field. Read per stroke:
            // the stroke before this one may have moved the focus.
            let on_list = self.focused() == Field::Zones;
            // The name box stops where SubSpace 1.34's does.
            let max = match self.focused() {
                Field::Name => MAX_NAME,
                Field::Password => MAX_PASSWORD,
                _ => MAX_FIELD,
            };
            let editing = self.focused() == Field::Password
                && (stroke.text.is_some_and(|c| !c.is_control())
                    || stroke.key == Some(KeyCode::Backspace));
            if editing {
                self.typed_for = self.place();
                if let Some(who) = self.account() {
                    self.typed_in_for(&who);
                }
                self.saved_in_box = false;
                self.cut_in_box = false;
                let given = self.given_for_zone.take().is_some();
                // The password this key wipes belongs to its own name and
                // zone, which may not be the one the form names now: keys
                // bunched into one frame can change the name first. Wiped,
                // it is the player's for that one too.
                let wiped = self.recalled.take();
                if wiped.is_some()
                    && let Some(who) = self.recalled_name.take()
                {
                    self.typed_in_for(&who);
                }
                if wiped.is_some() || given {
                    self.password.clear();
                    if stroke.key == Some(KeyCode::Backspace) {
                        continue;
                    }
                }
            }
            if let Some(c) = stroke.text
                && let Some(t) = self.text_mut()
                && !c.is_control()
                && t.chars().count() < max
            {
                t.push(c);
            }
            // Keys a person holds on purpose, repeats and all.
            match stroke.key {
                Some(KeyCode::Tab) if !shift => self.focus = (self.focus + 1) % count,
                Some(KeyCode::Tab) => self.focus = (self.focus + count - 1) % count,
                // The ships are drawn as a grid -- four across, two rows of
                // them, and spectator on a row under those -- so while the ship
                // has the focus, Up and Down walk that grid instead of stepping
                // straight out of it. "The back/up/down around the ships is
                // counter intuitive" was Up and Down leaving a visible grid the
                // moment they were pressed in it.
                Some(key @ (KeyCode::ArrowUp | KeyCode::ArrowDown))
                    if self.focused() == Field::Ship =>
                {
                    let down = key == KeyCode::ArrowDown;
                    if !self.step_ship_row(down) {
                        // Off the top of the grid or off the bottom of it: on to
                        // the next field, which is what these keys do everywhere
                        // else on the form. Nothing can trap the cursor, and
                        // nothing in the grid is reachable only by Tab.
                        self.focus = if down {
                            (self.focus + 1) % count
                        } else {
                            (self.focus + count - 1) % count
                        };
                    }
                }
                Some(KeyCode::ArrowDown) if !on_list => self.focus = (self.focus + 1) % count,
                Some(KeyCode::ArrowUp) if !on_list => self.focus = (self.focus + count - 1) % count,
                Some(key @ (KeyCode::ArrowLeft | KeyCode::ArrowRight))
                    if self.focused() == Field::Ship =>
                {
                    // Order: 1..8 then spectator.
                    let i = if self.ship == SPECTATOR { 8 } else { self.ship };
                    let i = if key == KeyCode::ArrowRight {
                        (i + 1) % 9
                    } else {
                        (i + 8) % 9
                    };
                    self.ship = if i == 8 { SPECTATOR } else { i };
                }
                Some(KeyCode::Backspace) => {
                    if let Some(t) = self.text_mut() {
                        t.pop();
                    }
                }
                _ => {}
            }
            // Keys that act once, however long they are held.
            match stroke.first_press() {
                // The screen used to label spectator `S = Spectator` and then
                // answer to no such key: the ship field takes no text, so the
                // S went nowhere. The label is gone -- spectator is a cell of
                // the ship grid now -- but the key it promised is here, and it
                // matches the in-game menu, where S has always meant this.
                // Only while the ship has the focus, so an S typed into a name
                // is still an S.
                Some(KeyCode::KeyS) if self.focused() == Field::Ship => {
                    self.ship = SPECTATOR;
                }
                // The tickbox: Space, as any tickbox, and nothing else -- unticking
                // deletes the saved password, so only a deliberate key does it.
                // Enter still plays, as it does on every line.
                Some(KeyCode::Space) if self.focused() == Field::Remember => {
                    self.toggle_remember();
                }
                Some(KeyCode::Escape) => return Some(Choice::Quit),
                Some(KeyCode::F2) => return Some(Choice::Options),
                Some(KeyCode::F3) => return Some(Choice::RefreshZones),
                Some(KeyCode::F5) => return Some(Choice::Sandbox),
                Some(KeyCode::Enter | KeyCode::NumpadEnter) => return self.submit(),
                _ => {}
            }
        }
        None
    }

    fn submit(&mut self) -> Option<Choice> {
        let server = self.server.trim();
        if !server.contains(':') {
            self.error = Some("Zone must be host:port".into());
            self.focus_on(Field::Server);
            return None;
        }
        if self.name.trim().is_empty() {
            self.error = Some("Enter a name".into());
            self.focus_on(Field::Name);
            return None;
        }
        // Typing stops at the limit, but a name can arrive longer from
        // `login.ini` or the settings file. It is shown whole and refused
        // here, not cut short, because a shorter name is someone else's.
        if self.name.trim().chars().count() > MAX_NAME {
            self.error = Some(format!("A name is at most {MAX_NAME} characters"));
            self.focus_on(Field::Name);
            return None;
        }
        // What SubSpace 1.34's own form refuses, in its words.
        if let Some(why) = name_refusal(self.name.trim()) {
            self.error = Some(why.into());
            self.focus_on(Field::Name);
            return None;
        }
        // Name and password go one Windows-1252 byte a character, as the
        // original client sends them: a character with no such byte is refused
        // here, never sent as something else.
        for (field, what) in [(Field::Name, "name"), (Field::Password, "password")] {
            let text = if field == Field::Name {
                self.name.trim()
            } else {
                self.password.as_str()
            };
            if let Err(c) = oss_session::windows_1252::encode(text) {
                // The name's character is shown; never one of the password's.
                self.error = Some(if field == Field::Name {
                    format!("The {what} has a character a zone cannot receive: {c}")
                } else {
                    format!("The {what} has a character a zone cannot receive")
                });
                self.focus_on(field);
                return None;
            }
        }
        self.error = None;
        // The five fields this form owns, over everything else the command line
        // asked for. The `..` is what stops the next option being dropped.
        Some(Choice::Connect(Box::new(ServerOptions {
            server: server.to_string(),
            name: self.name.trim().to_string(),
            password: self.password.clone(),
            arena: Some(self.arena.trim().to_string()).filter(|a| !a.is_empty()),
            ship: self.ship,
            ..(*self.base).clone()
        })))
    }
}

/// The deletes of a name's saved password this form has asked the store for,
/// or asked to check against a refused password, and not had an answer to:
/// shared by the form, which notes each as owed before asking
/// ([`Login::note_deletes`]), and the store's thread, which settles the note
/// when the answer comes ([`Asked::settle`]).
#[derive(Clone, Default)]
pub struct Asked(Arc<Mutex<BTreeMap<String, Open>>>);

/// Bookkeeping, not part of what the form holds: two forms are alike
/// whatever their open deletes.
impl PartialEq for Asked {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Asked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Asked")
    }
}

/// One name's deletes and checks still open, and what the store's answers
/// have made of its note so far this run.
#[derive(Default)]
struct Open {
    count: usize,
    /// The name was owed before the first of them, or a delete of it has
    /// failed since: a check that finds nothing to delete leaves the note.
    owed_before: bool,
    /// The note as the last answer that decided it left it. The form's own
    /// list hears of an answer only on a later frame, so this, not the list,
    /// says whether the name is owed when another delete or check of it is
    /// asked for in between.
    decided: Option<bool>,
}

/// What the store made of a delete, a check, or a save ([`Asked::settle`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    /// Nothing the delete was for is saved now: the name's entry and its
    /// older ones went, or a password a login with the name got in with was
    /// saved over them.
    Gone,
    /// The store could not delete, or could not check: owed.
    Failed,
    /// A check found nothing to delete: the name's saved password is another
    /// one, or there is none and no older entry holds the refused one.
    Clean,
}

impl Asked {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Open>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A delete or check of `who`'s saved password is about to be asked for:
    /// the note goes into `file` first. `owed`: the form has it owed already,
    /// which counts only until an answer this run has decided the note.
    fn open(&self, file: Option<&Path>, who: &str, owed: bool) {
        let mut all = self.lock();
        let had = file.is_some_and(|p| mark_delete_owed(p, who, true));
        let open = all.entry(who.to_string()).or_default();
        if open.count == 0 {
            open.owed_before = had || open.decided.unwrap_or(owed);
        }
        open.count += 1;
    }

    /// The store has answered one delete, check or save for `who`: `asked`
    /// when the form opened it ([`Asked::open`]); a start's retry and a save
    /// did not. Writes the note in `file` as the answer leaves it, and returns
    /// it when the answer decides it: owed (`true`) or not (`false`). A
    /// delete that went through, or a save, takes the note out only when no
    /// other delete or check of the name is still open. A check that finds
    /// nothing to delete takes it out only then and when the name was not
    /// owed before: a delete owed from before stays owed.
    pub fn settle(
        &self,
        file: Option<&Path>,
        who: &str,
        asked: bool,
        settled: Settled,
    ) -> Option<bool> {
        let mut all = self.lock();
        let open = all.entry(who.to_string()).or_default();
        if asked {
            open.count = open.count.saturating_sub(1);
        }
        let owed = match settled {
            // A check of the name still open wrote its own note first: it
            // decides the note when it answers, and is owed if it never does.
            Settled::Gone => {
                open.owed_before = false;
                (open.count == 0).then_some(false)
            }
            Settled::Failed => {
                open.owed_before = true;
                Some(true)
            }
            Settled::Clean => (asked && open.count == 0 && !open.owed_before).then_some(false),
        };
        if owed.is_some() {
            open.decided = owed;
        }
        if let (Some(path), Some(owed)) = (file, owed) {
            mark_delete_owed(path, who, owed);
        }
        owed
    }
}

/// Records in `login.ini` at `path` that a delete of `who`'s saved password
/// is owed, `owed`, or not ([`Login::delete_owed`]). The file is written only
/// if that changes it, and left alone if it cannot be read. Returns whether
/// the note was there before, as far as can be told: a file that cannot be
/// read counts as having it.
pub fn mark_delete_owed(path: &Path, who: &str, owed: bool) -> bool {
    let _held = FILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(old) = read_file(path) else {
        return true;
    };
    let is_it = |line: &str| {
        is_owed_line(line)
            && line
                .split_once('=')
                .is_some_and(|(_, v)| oss_credstore::account(v).as_deref() == Some(who))
    };
    let had = old.lines().any(is_it);
    if had == owed {
        return had;
    }
    let mut text: String = old
        .lines()
        .filter(|l| !is_it(l))
        .flat_map(|l| [l, "\n"])
        .collect();
    if owed {
        text.push_str(&format!("{DELETE_OWED} = {who}\n"));
    }
    write_file(path, &text);
    had
}

fn is_owed_line(line: &str) -> bool {
    line.split_once('=')
        .is_some_and(|(k, _)| k.trim() == DELETE_OWED)
}

/// What `login.ini` at `path` holds now: empty when there is none yet, and
/// `None` when it cannot be read, so that it is not written again without
/// what it holds.
fn read_file(path: &Path) -> Option<String> {
    readable(path, std::fs::read(path))
}

fn readable(path: &Path, read: std::io::Result<Vec<u8>>) -> Option<String> {
    match read {
        Ok(text) => Some(String::from_utf8_lossy(&text).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(e) => {
            log::warn!(
                "couldn't read {}, so it is left as it is: {e}",
                path.display()
            );
            None
        }
    }
}

/// Writes `login.ini` whole: to a file beside it, then put in its place, so
/// a client that crashes or is stopped part-way leaves the old one. The new
/// one is not flushed to the disk first, so a power cut can still lose it.
/// When it cannot be put in place -- on Windows, another program has the
/// file open without letting it be deleted -- it is written over in place
/// instead ([`write_over`]), which such a program may still allow. When the
/// file beside cannot be written -- a full disk, say -- nothing is.
fn write_file(path: &Path, text: &str) {
    use std::io::Write;
    write_file_by(
        path,
        text,
        |from, to| std::fs::rename(from, to),
        |file, bytes| file.write_all(bytes),
    );
}

/// [`write_file`], putting the file beside in place with `replace`, and
/// writing over in place, if it comes to that, with `write`.
fn write_file_by(
    path: &Path,
    text: &str,
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) {
    let mut beside = path.as_os_str().to_owned();
    beside.push(".new");
    let beside = PathBuf::from(beside);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| std::fs::write(&beside, text));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&beside);
        log::warn!(
            "couldn't save {}: couldn't write {}: {e}",
            path.display(),
            beside.display()
        );
        return;
    }
    if let Err(e) = replace(&beside, path) {
        let _ = std::fs::remove_file(&beside);
        log::info!(
            "couldn't put {} in place of {}, so it is written over in place: {e}",
            beside.display(),
            path.display()
        );
        if let Err(e) = write_over(path, text, write) {
            log::warn!(
                "couldn't save {}: writing it over in place failed: {e}",
                path.display()
            );
        }
    }
}

/// Writes `text` over the file at `path` from its start, then cuts the file
/// to that length: never emptied first, so a write that is refused once the
/// file is open leaves it as it was.
/// `write` puts the text into the open file.
fn write_over(
    path: &Path,
    text: &str,
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    write(&mut file, text.as_bytes())?;
    file.set_len(text.len() as u64)
}

fn ship_name(ship: u8) -> String {
    if ship == SPECTATOR {
        "spec".into()
    } else {
        (ship + 1).to_string()
    }
}

fn parse_ship(v: &str) -> Option<u8> {
    if v.eq_ignore_ascii_case("spec") {
        return Some(SPECTATOR);
    }
    v.parse::<u8>()
        .ok()
        .filter(|s| (1..=8).contains(s))
        .map(|s| s - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unticking Remember deletes the saved password, so what is in the box is
    /// no longer marked as it: a later wrong-password refusal does not ask for
    /// the same entry to be deleted a second time.
    #[test]
    fn unticking_remember_unmarks_the_saved_password() {
        let mut l = Login {
            name: "Pilot".into(),
            server: "zone.example:5000".into(),
            remember: true,
            password: "Invented12".into(),
            saved_in_box: true,
            ..Login::default()
        };
        l.set_vault(true);
        l.toggle_remember();
        assert!(!l.saved_in_box && !l.cut_in_box, "unmarked");
        assert!(l.take_forget().is_some(), "the untick deletes it");
        l.came_back(true, true);
        assert_eq!(l.take_forget(), None, "no second delete");
    }

    /// The keystrokes a frame of these keys and this text arrives as.
    ///
    /// Text first, then the keys, which is the order the form used to apply them
    /// in when they were two lists — so a test that still passes is one whose
    /// meaning the single list did not change.
    fn strokes(keys: &[KeyCode], typed: &str) -> Vec<Stroke> {
        let mut v: Vec<Stroke> = typed.chars().map(Stroke::text).collect();
        v.extend(keys.iter().copied().map(Stroke::press));
        v
    }

    /// Held Backspace deleted one character per press, because the OS
    /// repeats were thrown away before anything could read them.
    #[test]
    fn a_held_backspace_clears_the_field() {
        let mut l = Login::load(None, Some("Ace"), Box::new(Login::default().into_base()));
        l.focus = 0;
        assert_eq!(l.name, "Ace");
        // One frame of a key held down: the press, then the OS repeating it.
        let held = [
            Stroke::press(KeyCode::Backspace),
            Stroke::press(KeyCode::Backspace).repeated(true),
            Stroke::press(KeyCode::Backspace).repeated(true),
        ];
        l.input(&held, false);
        assert_eq!(l.name, "", "a held Backspace clears the field");
    }

    /// An Enter still down from answering something in another window --
    /// whatever was answered to bring this one up -- is reported by the window,
    /// as it gains the focus, as a press it made up. Taken as a keystroke it
    /// pressed Play the moment the form appeared, before a saved password could
    /// be filled in. Held, it presses nothing; pressed again here, it plays.
    #[test]
    fn an_enter_held_from_another_window_does_not_press_play() {
        use super::super::input::InputState;
        let mut l = Login::load(None, Some("Pilot"), Box::new(Login::default().into_base()));
        let mut input = InputState::default();

        input.window_key(Some(KeyCode::Enter), "\r", true, false, true);
        assert_eq!(l.input(&input.take_strokes(), false), None, "no Play");
        assert!(input.held(KeyCode::Enter), "but it is down");

        input.window_key(Some(KeyCode::Enter), "", false, false, false);
        input.window_key(Some(KeyCode::Enter), "\r", true, false, false);
        assert!(
            matches!(
                l.input(&input.take_strokes(), false),
                Some(Choice::Connect(_))
            ),
            "pressed in this window, Enter plays"
        );
    }

    /// The other half of one keystroke being one thing: a Backspace lands where
    /// it was typed rather than after everything else in the frame.
    #[test]
    fn a_backspace_lands_between_the_characters_either_side_of_it() {
        let mut l = Login::load(None, None, Box::new(Login::default().into_base()));
        assert_eq!(l.focused(), Field::Name);
        l.input(
            &[
                Stroke::press(KeyCode::KeyA).typing('a'),
                Stroke::press(KeyCode::KeyB).typing('b'),
                Stroke::press(KeyCode::Backspace),
                Stroke::press(KeyCode::KeyC).typing('c'),
            ],
            false,
        );
        assert_eq!(l.name, "ac", "not abc with the end bitten off");
    }

    /// "The back/up/down around the ships and zones is also counter intuitive."
    /// The ships are drawn as a grid and Up/Down used to leave it on the first
    /// press, so the second row could only be reached by pressing Right four
    /// times.
    #[test]
    fn up_and_down_walk_the_ship_grid_and_then_leave_it() {
        let mut l = Login::load(None, Some("Ace"), Box::new(Login::default().into_base()));
        l.focus_on(Field::Ship);
        l.ship = 0;

        // Down steps a whole row, which is what the four-across grid looks like.
        l.input(&strokes(&[KeyCode::ArrowDown], ""), false);
        assert_eq!((l.focused(), l.ship), (Field::Ship, 4), "top row to bottom");
        // Below the bottom row is spectator, drawn as a row of its own.
        l.input(&strokes(&[KeyCode::ArrowDown], ""), false);
        assert_eq!((l.focused(), l.ship), (Field::Ship, SPECTATOR));
        // And below spectator there is no row, so the focus leaves the field.
        l.input(&strokes(&[KeyCode::ArrowDown], ""), false);
        assert_eq!(
            l.focused(),
            Field::Zones,
            "out of the grid, not trapped in it"
        );

        // Back up the same way.
        l.focus_on(Field::Ship);
        l.input(&strokes(&[KeyCode::ArrowUp], ""), false);
        assert_eq!(
            (l.focused(), l.ship),
            (Field::Ship, 4),
            "spectator to the row above"
        );
        l.input(&strokes(&[KeyCode::ArrowUp], ""), false);
        assert_eq!((l.focused(), l.ship), (Field::Ship, 0));
        // Above the top row there is no row either.
        l.input(&strokes(&[KeyCode::ArrowUp], ""), false);
        assert_eq!(l.focused(), Field::Server, "the field above the ships");
    }

    /// Every cell of the grid can be reached with Up and Down alone, which is
    /// the property that makes the keys worth changing at all: a choice you can
    /// only get to with Left/Right is a choice someone will not find.
    #[test]
    fn every_ship_is_reachable_down_the_grid() {
        for start in 0..Login::SHIP_COLUMNS {
            let mut l = Login::load(None, None, Box::new(Login::default().into_base()));
            l.focus_on(Field::Ship);
            l.ship = start;
            l.input(&strokes(&[KeyCode::ArrowDown], ""), false);
            assert_eq!(
                l.ship,
                start + Login::SHIP_COLUMNS,
                "straight down a column"
            );
            l.input(&strokes(&[KeyCode::ArrowDown], ""), false);
            assert_eq!(l.ship, SPECTATOR, "and on to spectator");
        }
    }

    /// A key that types a character now arrives carrying it, which is what a
    /// scripted `--press` could not do: the form read characters, so every field
    /// ignored it.
    #[test]
    fn a_scripted_key_fills_a_field() {
        let mut l = Login::load(None, None, Box::new(Login::default().into_base()));
        let typed: Vec<Stroke> = "ace"
            .chars()
            .zip([KeyCode::KeyA, KeyCode::KeyC, KeyCode::KeyE])
            .map(|(c, k)| Stroke::press(k).typing(c))
            .collect();
        l.input(&typed, false);
        assert_eq!(l.name, "ace");
        // And Enter still acts once however long it is held.
        l.server = "zone.example:5000".into();
        let held_enter = [
            Stroke::press(KeyCode::Enter),
            Stroke::press(KeyCode::Enter).repeated(true),
        ];
        assert!(matches!(
            l.input(&held_enter, false),
            Some(Choice::Connect(_))
        ));
    }

    /// Every option the command line accepts has to survive the trip through this
    /// screen. It is written as a whole-struct comparison on purpose: the `..base`
    /// means a field added to [`ServerOptions`] is expected to be carried without
    /// anyone editing this test, and the five named fields are exactly the ones the
    /// form is allowed to change. Listing fields by hand is what dropped `--freq`,
    /// `--follow`, `--attach`, `--record` and `--new-user` in the first place, so
    /// this test refuses to do it either.
    #[test]
    fn the_form_carries_every_option_it_does_not_own() {
        use std::path::PathBuf;
        let base = ServerOptions {
            // The fields the form owns. It replaces all five, so their values here
            // only have to differ from what the form will put in their place.
            server: "ignored:1".into(),
            name: "ignored".into(),
            password: "ignored".into(),
            arena: Some("ignored".into()),
            ship: 7,
            // Everything else, each set to something no default would produce.
            freq: Some(42),
            follow: Some("Someone".into()),
            attach: Some("Teammate".into()),
            record: Some(PathBuf::from("visit.ossr")),
            security: oss_session::security::SecurityMode::parse(
                "opensec",
                &oss_session::security::MechanismRegistry::builtin(),
            )
            .unwrap(),
            known_servers: Some(PathBuf::from("known.txt")),
            identities: Some(PathBuf::from("ids.txt")),
            machine_id_file: Some(PathBuf::from("mid.txt")),
            new_user: true,
        };

        let mut l = Login::load(None, Some("Ace"), Box::new(base.clone()));
        l.server = "zone.example:5000".into();
        l.name = "Ace".into();
        l.password = "pw".into();
        l.arena = "duel".into();
        l.ship = 2;
        let Some(Choice::Connect(got)) = l.input(&strokes(&[KeyCode::Enter], ""), false) else {
            panic!("expected connect");
        };

        assert_eq!(
            *got,
            ServerOptions {
                server: "zone.example:5000".into(),
                name: "Ace".into(),
                password: "pw".into(),
                arena: Some("duel".into()),
                ship: 2,
                ..base
            }
        );
    }

    #[test]
    fn the_command_line_fills_the_form_in() {
        // What the command line gave beats what was remembered, except the ship,
        // which the parser cannot tell from its own default.
        let base = ServerOptions {
            server: "given:5000".into(),
            name: "Given".into(),
            password: "pw".into(),
            arena: Some("duel".into()),
            ..Login::default().into_base()
        };
        let l = Login::load(None, Some("FromSettings"), Box::new(base));
        assert_eq!(
            (
                l.server.as_str(),
                l.name.as_str(),
                l.password.as_str(),
                l.arena.as_str()
            ),
            ("given:5000", "Given", "pw", "duel")
        );
    }

    /// A derived `Debug` on anything holding a password is a leak waiting for the
    /// first `log::debug!`, and the first one is always added by someone chasing a
    /// different bug. Both of these are printed whenever an `assert_eq!` on them
    /// fails, so the leak had a live path even with no logging at all.
    #[test]
    fn neither_the_form_nor_the_options_can_print_the_password() {
        let mut l = Login::load(None, Some("Ace"), Box::new(Login::default().into_base()));
        l.password = "hunter2-in-the-clear".into();
        let shown = format!("{l:?}");
        assert!(!shown.contains("hunter2"), "the form printed it: {shown}");
        assert!(shown.contains("<redacted>"), "and says so: {shown}");
        // The rest is still readable, which is the point of redacting the field
        // rather than the type.
        assert!(shown.contains("Ace"), "the name is still there: {shown}");

        let opts = ServerOptions {
            password: "hunter2-in-the-clear".into(),
            ..Login::default().into_base()
        };
        let shown = format!("{opts:?}");
        assert!(
            !shown.contains("hunter2"),
            "the options printed it: {shown}"
        );
        assert!(shown.contains("<redacted>"), "and say so: {shown}");
    }

    /// The merged start-up screen walked the way a person walks it: tab down the
    /// profile typing as you go, pick a ship, and press Enter.
    ///
    /// This is not a substitute for somebody actually sitting at it — nobody has —
    /// but the submit path had no coverage of its own at all, and the commit that
    /// merged the three screens changed it. Everything here goes through
    /// `input`, so the focus order, the typing and the Enter are exercised rather
    /// than the fields being set from the outside.
    #[test]
    fn a_person_walking_the_form_arrives_at_the_right_zone() {
        let mut l = Login::load(None, None, Box::new(Login::default().into_base()));
        assert_eq!(l.focused(), Field::Name, "no saved name: start at the name");

        l.input(&strokes(&[], "Ace"), false);
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        assert_eq!(l.focused(), Field::Password);
        l.input(&strokes(&[], "pw"), false);
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        assert_eq!(l.focused(), Field::Arena);
        l.input(&strokes(&[], "duel"), false);
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        assert_eq!(l.focused(), Field::Server);

        // Clear what was remembered and type an address, one key at a time.
        for _ in 0..l.server.chars().count() {
            l.input(&strokes(&[KeyCode::Backspace], ""), false);
        }
        assert_eq!(l.server, "");
        l.input(&strokes(&[], "zone.example:5000"), false);

        l.input(&strokes(&[KeyCode::Tab], ""), false);
        assert_eq!(l.focused(), Field::Ship);
        // From a known ship, so this tests the movement and not the default.
        l.ship = 0;
        l.input(&strokes(&[KeyCode::ArrowRight], ""), false);
        assert_eq!(l.value(Field::Ship), "2", "right moves on a ship");

        // And on to the zone list, where Enter still plays rather than being eaten.
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        assert_eq!(l.focused(), Field::Zones);
        let Some(Choice::Connect(opts)) = l.input(&strokes(&[KeyCode::Enter], ""), false) else {
            panic!("Enter on the form should play");
        };
        assert_eq!(
            (
                opts.server.as_str(),
                opts.name.as_str(),
                opts.password.as_str(),
                opts.arena.as_deref(),
                opts.ship
            ),
            ("zone.example:5000", "Ace", "pw", Some("duel"), 1)
        );
        assert_eq!(l.error, None);
    }

    #[test]
    fn typing_moving_and_connecting() {
        let mut l = Login::load(None, Some("Ace"), Box::new(Login::default().into_base()));
        // A name was remembered, so the cursor starts on the password.
        assert_eq!(l.focused(), Field::Password);
        assert_eq!(l.input(&strokes(&[], "pw"), false), None);
        assert_eq!(l.value(Field::Password), "**");
        l.input(
            &strokes(
                &[KeyCode::ArrowDown, KeyCode::ArrowDown, KeyCode::ArrowDown],
                "",
            ),
            false,
        );
        assert_eq!(l.focused(), Field::Ship);
        l.ship = 0;
        l.input(&strokes(&[KeyCode::ArrowLeft], "x"), false);
        assert_eq!(l.value(Field::Ship), "spec");
        l.input(
            &strokes(&[KeyCode::ArrowRight, KeyCode::ArrowRight], ""),
            false,
        );
        assert_eq!(l.value(Field::Ship), "2");
        // One more step reaches the zone list, which takes no text and gives Up and
        // Down to the list instead of to the form.
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        assert_eq!(l.focused(), Field::Zones);
        l.input(
            &strokes(&[KeyCode::ArrowDown, KeyCode::ArrowUp], "zzz"),
            false,
        );
        assert_eq!(l.focused(), Field::Zones);
        assert_eq!(l.value(Field::Zones), "");
        let Some(Choice::Connect(o)) = l.input(&strokes(&[KeyCode::Enter], ""), false) else {
            panic!("expected connect");
        };
        assert_eq!(
            (o.name.as_str(), o.password.as_str(), o.ship, o.arena),
            ("Ace", "pw", 1, None)
        );
        assert_eq!(
            l.input(&strokes(&[KeyCode::F5], ""), false),
            Some(Choice::Sandbox)
        );
        assert_eq!(
            l.input(&strokes(&[KeyCode::F2], ""), false),
            Some(Choice::Options)
        );
        assert_eq!(
            l.input(&strokes(&[KeyCode::F3], ""), false),
            Some(Choice::RefreshZones)
        );
        assert_eq!(
            l.input(&strokes(&[KeyCode::Escape], ""), false),
            Some(Choice::Quit)
        );
    }

    /// A `--server` start with no password opens the form and lets it play by
    /// itself. That form must send what straight in would have sent: not the
    /// arena, name or ship left in `login.ini` from the last time the form was
    /// used for some other zone.
    #[test]
    fn the_command_lines_form_carries_nothing_left_over_in_login_ini() {
        let dir = std::env::temp_dir().join(format!("oss-login-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ini = dir.join("login.ini");
        std::fs::write(
            &ini,
            "server = 127.0.0.1:7000\nname = Other\narena = leftover\nship = 3\n",
        )
        .expect("login.ini");
        let z = ServerOptions {
            server: "127.0.0.1:5000".into(),
            name: "Pilot".into(),
            ..Login::default().into_base()
        };
        let mut l = Login::load(Some(&ini), None, Box::new(z.clone()));
        assert_eq!(l.arena, "leftover", "the form a player fills in keeps it");
        l.as_command_line(&z);
        let Some(Choice::Connect(o)) = l.play() else {
            panic!("expected connect");
        };
        assert_eq!(
            (o.server.as_str(), o.name.as_str(), o.arena, o.ship),
            ("127.0.0.1:5000", "Pilot", None, SPECTATOR),
            "what --server --name sent straight in"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Both ship fallbacks are spectator.
    ///
    /// The form used to default to 0 while the `ServerOptions` it carries
    /// defaulted to `SPECTATOR` eight lines below -- two contradictory
    /// defaults in one function -- and a malformed `ship` in `login.ini` fell
    /// back to 0 as well. 0 is Warbird, so reaching a zone through this
    /// screen asked it to spawn us straight into a ship, while
    /// `--server --name` asked to spectate. A capture of a real client shows
    /// it spectating on a first visit.
    #[test]
    fn an_unset_or_unreadable_ship_means_spectator_not_warbird() {
        let base = || Login::default().base;
        assert_eq!(Login::default().ship, SPECTATOR, "the form's own default");
        assert_eq!(
            Login::default().base.ship,
            SPECTATOR,
            "and the options it carries, which already agreed"
        );

        let dir = std::env::temp_dir().join(format!("oss-login-ship-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ini = dir.join("login.ini");

        std::fs::write(
            &ini,
            "ship = not-a-ship
",
        )
        .expect("write");
        assert_eq!(
            Login::load(Some(&ini), None, base()).ship,
            SPECTATOR,
            "an unreadable ship must not quietly mean Warbird"
        );

        // A ship the player really did choose still survives a round trip.
        std::fs::write(
            &ini,
            "ship = 3
",
        )
        .expect("write");
        assert_eq!(
            Login::load(Some(&ini), None, base()).ship,
            2,
            "ship 3 is index 2"
        );
        std::fs::write(
            &ini,
            "ship = spec
",
        )
        .expect("write");
        assert_eq!(Login::load(Some(&ini), None, base()).ship, SPECTATOR);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SubSpace 1.34's name box stops at 23 characters, and so does this one.
    /// The password box stops at 31, the most a login carries, as the
    /// original's does: silently, with nothing said. A longer name that
    /// arrives from the settings is shown whole and refused at Enter, not cut
    /// short into somebody else's.
    #[test]
    fn the_name_box_stops_at_23_characters() {
        let mut l = Login::load(None, None, Box::new(Login::default().into_base()));
        assert_eq!(l.focused(), Field::Name);
        l.input(&strokes(&[], "Abcdefghijklmnopqrs1234567890"), false);
        assert_eq!(l.name, "Abcdefghijklmnopqrs1234");
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        assert_eq!(l.focused(), Field::Password);
        l.input(&strokes(&[], "a password of thirty letters.."), false);
        assert_eq!(l.password.chars().count(), 30);
        l.input(&strokes(&[], "and ten more"), false);
        assert_eq!(l.password, "a password of thirty letters..a", "31");
        assert_eq!(l.error, None, "nothing said");

        let mut l = Login::load(
            None,
            Some("Abcdefghijklmnopqrs12345"),
            Box::new(Login::default().into_base()),
        );
        assert_eq!(l.name.chars().count(), 24, "shown whole");
        assert_eq!(l.input(&strokes(&[KeyCode::Enter], ""), false), None);
        assert_eq!(l.error.as_deref(), Some("A name is at most 23 characters"));
        assert_eq!(l.focused(), Field::Name);
        l.input(&strokes(&[KeyCode::Backspace], ""), false);
        assert!(matches!(
            l.input(&strokes(&[KeyCode::Enter], ""), false),
            Some(Choice::Connect(_))
        ));
    }

    /// SubSpace 1.34's own form refuses a name with a colon in it, and one
    /// that starts with a symbol, in these words; so does this one. Anything
    /// else that box takes goes through, `%` and `,` included.
    #[test]
    fn a_colon_or_a_leading_symbol_is_refused_as_subspace_134_does() {
        for (name, why) in [
            ("Ab:cd", Some("Player name cannot contain a colon.")),
            ("_Abcd", Some("Player name cannot start with a symbol.")),
            ("Mr,Ed%", None),
        ] {
            let mut l = Login::load(None, Some(name), Box::new(Login::default().into_base()));
            let played = l.input(&strokes(&[KeyCode::Enter], ""), false);
            assert_eq!(l.error.as_deref(), why, "{name:?}");
            assert_eq!(played.is_some(), why.is_none(), "{name:?}");
        }
    }

    #[test]
    fn checks_fields_and_remembers_all_but_the_password() {
        let mut l = Login::load(None, None, Box::new(Login::default().into_base()));
        assert_eq!(l.focused(), Field::Name);
        assert_eq!(l.input(&strokes(&[KeyCode::Enter], ""), false), None);
        assert_eq!(l.error.as_deref(), Some("Enter a name"));
        l.input(&strokes(&[], "Bob"), false);
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        l.input(&strokes(&[], "secret"), false);
        l.input(&strokes(&[KeyCode::Tab], ""), false);
        l.input(&strokes(&[], "duel"), false);
        l.input(&strokes(&[KeyCode::Tab, KeyCode::Backspace], ""), false);
        assert_eq!(l.focused(), Field::Server);
        assert_eq!(l.server, "127.0.0.1:500");
        // A zone address with no port is refused, and the cursor goes to the field
        // that is wrong rather than to the top of the form.
        l.input(&strokes(&[], "0"), false);
        l.server = "nowhere".into();
        assert_eq!(l.input(&strokes(&[KeyCode::Enter], ""), false), None);
        assert_eq!(l.error.as_deref(), Some("Zone must be host:port"));
        assert_eq!(l.focused(), Field::Server);
        l.server = "127.0.0.1:5000".into();
        let dir = std::env::temp_dir().join(format!("oss-login-{}", std::process::id()));
        let path = dir.join(FILE_NAME);
        l.save(&path);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret"));
        let back = Login::load(
            Some(&path),
            Some("Other"),
            Box::new(Login::default().into_base()),
        );
        assert_eq!(
            (
                back.server.as_str(),
                back.name.as_str(),
                back.arena.as_str()
            ),
            ("127.0.0.1:5000", "Bob", "duel")
        );
        assert!(back.password.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `login.ini` that is there at start but cannot be read: its notes
    /// are not known, so every name counts as owed and none is retried. One
    /// that is not there at all owes nothing.
    #[test]
    fn an_unreadable_login_ini_owes_every_name() {
        let dir = std::env::temp_dir().join(format!("oss-login-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A folder where the file should be: it is there, and cannot be read.
        std::fs::create_dir_all(dir.join(FILE_NAME)).expect("dir");
        let base = || Box::new(Login::default().into_base());
        let l = Login::load(Some(&dir.join(FILE_NAME)), Some("Pilot"), base());
        assert!(l.unread_at_start);
        assert!(l.is_owed("pilot") && l.is_owed("anyone"));
        assert!(l.owed_at_start.is_empty(), "nothing to delete");
        let l = Login::load(Some(&dir.join("none.ini")), Some("Pilot"), base());
        assert!(!l.unread_at_start);
        assert!(!l.is_owed("pilot"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `login.ini` another program holds open without letting it be
    /// deleted cannot be replaced, but may be written over: the note still
    /// goes in, and nothing is left beside it.
    #[cfg(windows)]
    #[test]
    fn login_ini_held_open_is_written_in_place() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("oss-login-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ini = dir.join(FILE_NAME);
        std::fs::write(
            &ini,
            "name = Pilot
",
        )
        .expect("written");
        // Shared for reading and writing, not for deleting.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&ini)
            .expect("held");
        assert!(!mark_delete_owed(&ini, "ace", true), "not there before");
        drop(held);
        let text = std::fs::read_to_string(&ini).expect("read");
        assert!(text.contains("name = Pilot"), "{text:?}");
        assert!(text.contains("delete owed = ace"), "{text:?}");
        let beside: Vec<_> = std::fs::read_dir(&dir).expect("dir").collect();
        assert_eq!(beside.len(), 1, "nothing left beside it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `login.ini` the file beside cannot be put in place of is written
    /// over in place, and cut to the new text's length; nothing is left
    /// beside it. A file beside that cannot be written leaves `login.ini`
    /// as it was: a full disk, say, does not empty it.
    #[test]
    fn login_ini_not_replaced_is_written_over_in_place() {
        let dir = std::env::temp_dir().join(format!("oss-login-over-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ini = dir.join(FILE_NAME);
        let old = "server = zone.example:5000\nname = Pilot\ndelete owed = ace\n";
        let write_all = |file: &mut std::fs::File, bytes: &[u8]| {
            use std::io::Write;
            file.write_all(bytes)
        };
        std::fs::write(&ini, old).expect("written");
        write_file_by(
            &ini,
            "name = Pilot\n",
            |_, _| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            write_all,
        );
        assert_eq!(
            std::fs::read_to_string(&ini).expect("read"),
            "name = Pilot\n"
        );
        let beside: Vec<_> = std::fs::read_dir(&dir).expect("dir").collect();
        assert_eq!(beside.len(), 1, "nothing left beside it");

        // A folder where the file beside goes: it cannot be written, and
        // nothing is written over in place either.
        std::fs::write(&ini, old).expect("written");
        std::fs::create_dir_all(dir.join(format!("{FILE_NAME}.new"))).expect("dir");
        assert!(mark_delete_owed(&ini, "ace", false), "there before");
        assert_eq!(std::fs::read_to_string(&ini).expect("read"), old);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `login.ini` that cannot be replaced, and whose write over in place
    /// is refused once the file is open -- another program holds a lock on
    /// its contents, say -- is left as it was: never emptied first, nor cut
    /// short, and nothing is left beside it.
    #[test]
    fn login_ini_written_over_and_refused_is_left_as_it_was() {
        let dir = std::env::temp_dir().join(format!("oss-login-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ini = dir.join(FILE_NAME);
        let old = "server = zone.example:5000\nname = Pilot\ndelete owed = ace\n";
        std::fs::write(&ini, old).expect("written");
        let refused = || Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        write_file_by(&ini, "name = Pilot\n", |_, _| refused(), |_, _| refused());
        assert_eq!(std::fs::read_to_string(&ini).expect("read"), old);
        let beside: Vec<_> = std::fs::read_dir(&dir).expect("dir").collect();
        assert_eq!(beside.len(), 1, "nothing left beside it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `login.ini` is written whole, through a file beside it that is then
    /// put in its place, keeping its delete-owed notes; and one that cannot
    /// be read for any reason but not being there is left as it is, rather
    /// than written again without its notes.
    #[test]
    fn login_ini_is_written_whole_and_left_alone_unread() {
        use std::io::{Error, ErrorKind};
        let p = Path::new(FILE_NAME);
        assert_eq!(
            readable(p, Err(Error::from(ErrorKind::PermissionDenied))),
            None
        );
        assert_eq!(readable(p, Err(Error::from(ErrorKind::Other))), None);
        assert_eq!(
            readable(p, Err(Error::from(ErrorKind::NotFound))).as_deref(),
            Some("")
        );
        let dir = std::env::temp_dir().join(format!("oss-login-whole-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ini = dir.join(FILE_NAME);
        std::fs::write(&ini, "name = Old\ndelete owed = ace\n").expect("written");
        let l = Login {
            name: "Pilot".into(),
            ..Login::default()
        };
        l.save(&ini);
        let text = std::fs::read_to_string(&ini).expect("read");
        assert!(text.contains("name = Pilot"), "{text:?}");
        assert!(text.contains("delete owed = ace"), "{text:?}");
        assert!(!text.contains("Old"), "{text:?}");
        let beside: Vec<_> = std::fs::read_dir(&dir).expect("dir").collect();
        assert_eq!(beside.len(), 1, "nothing left beside it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
