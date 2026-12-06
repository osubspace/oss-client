//! An adversarial, model-based test of the login, name and password path.
//!
//! Hand-written tests of this path kept missing sequences: each one checks the
//! order of events its author thought of. This one generates long random
//! orders -- typing, Backspace, the first key over a saved password, names and
//! zones typed and picked, Remember, Enter and clicks on Play at every timing,
//! the password store answering early, late, never, locked or failing, every
//! answer a zone can give, cancels, timeouts, redirects, back from the game,
//! quitting and starting again with the same store -- and after every step
//! checks what the real code did against a small model written from the rules
//! and from nothing else.
//!
//! **What is real:** [`Login`], [`remember::Recall`], [`remember::Hold`],
//! [`remember::Vault`], [`EnterGuard`], the zone list, [`form_frame`],
//! [`back_on_the_form`], [`entered`], the new-account [`Prompt`], and the
//! password store's one background thread. In the wire test, [`Online`] and
//! the session under it too, against zones this file binds on 127.0.0.1.
//!
//! **What is a copy:** the few lines of `App::frame` that stand between those
//! -- the `Choice::Connect` arm, the connecting screen, `back_to_front_end`.
//! They are inline in a function that needs a window, so the harness repeats
//! them ([`World::connect`], [`World::connecting_frame`], [`World::back`]).
//!
//! **The model never reads the form's own bookkeeping** (`recalled`,
//! `typed_for`, `typed_in`, `reopens_when_saved`, `closed`, `saved_in_box`,
//! `offered`). It reads only what a player can see -- the name, the zone,
//! which line has the cursor, the tick -- and keeps its own account of what
//! is in the password box and why, from the keys pressed, what the store was
//! seen to answer, and what zones said.
//!
//! The invariants, checked after every step:
//!
//! * **I1** nothing is sent unless the player pressed Enter or Play for it, on
//!   a form the command line opened with no password as on any other;
//! * **I2** what is sent is exactly the password in the box: never a saved
//!   one after the player cleared or edited the box, never another name's or
//!   zone's, never empty, NUL-led, nothing but spaces, or longer than a login
//!   carries;
//! * **I3** a password refused as wrong is not sent again unless the player
//!   typed it again. A password the player typed and sent there since the
//!   refusal -- wherever on the form they typed it -- is their own new try:
//!   if that login ends some other way it comes back in the box, and one more
//!   deliberate Enter sends it, as both original clients do;
//! * **I4** a saved password refused as wrong, untouched -- whole, or cut to
//!   what a login carries -- by the zone picked is deleted, once the store has
//!   it; a typed one the same as the one saved may be. A delete the store
//!   refuses is owed, and so is a typed one's check the store cannot make
//!   (it cannot read, or the name has no saved password and an older entry
//!   will not list, read or go, or there is no store), and so is one the
//!   store never answers before the program ends: the name's box is never
//!   filled while it is, and the next start's first form with a store asks
//!   again (**I4/owed**), unless a password has been saved for the name
//!   since;
//! * **I5** a password is saved only after the zone accepts and checks it,
//!   under the name on the form, or as I9 adopts one at a start;
//! * **I6** a box the player typed or deleted in stays the player's for that
//!   name, in every zone, however often the name or zone changes and changes
//!   back, until the store has saved a password a login with that name got in
//!   with (part of the box check: the store may fill only a box the player has
//!   not touched);
//! * **I7** one Play, at most one login (in the wire test: counted at the zone);
//! * **I8** nothing is deleted from the store except by an untick or by I4,
//!   besides what I9 allows;
//! * **I9** the entries an older version kept for a name in each zone are,
//!   at each start: adopted as the name's own, and deleted, when the name has
//!   none and they all hold one password; deleted when the name has its own;
//!   left alone when they differ. Deleting a name's own entry deletes them
//!   too. Nothing else deletes one;
//! * **BOX** the box holds exactly what the model says after every frame;
//! * **L1** a click on Play with a name, a zone and a password that is more
//!   than spaces does send.
//!
//! Run it by itself, on one thread -- the password store's thread is one for
//! the whole process, and other tests' jobs would share it:
//!
//! ```text
//! cargo test -p oss-client --lib login_adversarial -- --test-threads=1 --nocapture
//! ```
//!
//! `OSS_ADV_STEPS` sets the number of steps (default 30000), `OSS_ADV_SEED`
//! the first seed, `OSS_ADV_SKIP` a comma-separated list of violation classes
//! to pass over beside [`KNOWN`], `OSS_ADV_STRICT=1` to pass over none,
//! `OSS_ADV_OUT` a file to write counterexamples to.

use super::*;
use crate::game::login::Field;
use crate::game::remember::{Hold, Recall, Vault};
use oss_credstore::{MemoryStore, PasswordStore, StoreError};
use oss_session::directory::ZoneInfo;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::mpsc;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const WRONG: u8 = oss_proto::s2c::login_code::BAD_PASSWORD;
const NO_SCORES: u8 = oss_proto::s2c::login_code::NO_SCORES;
const ANSWER_WAIT: Duration = crate::game::ANSWER_WAIT;
const BOX_MAX: usize = 31;
const NAME_MAX: usize = 23;
const FIELD_MAX: usize = 64;

// ---------------------------------------------------------------------------
// A small seeded generator, so the harness needs no crate the client lacks.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

// ---------------------------------------------------------------------------
// The password store: in memory, with a gate, failures, and a record.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Op {
    Load {
        who: String,
        got: Result<Option<String>, ()>,
    },
    Save {
        who: String,
        password: String,
        ok: bool,
    },
    Forget {
        who: String,
        ok: bool,
    },
    /// Every entry, listed: what each held at the time, so the model can say
    /// what adopting the older entries must do.
    List {
        got: Result<BTreeMap<String, String>, ()>,
    },
}

#[derive(Default)]
struct CtlState {
    kept: BTreeMap<String, String>,
    /// Shut: every call waits for a permit.
    gated: bool,
    permits: usize,
    waiting: usize,
    done: u64,
    fail_load: bool,
    fail_save: bool,
    fail_forget: bool,
    /// The program has ended with the store not answering: a call still
    /// waiting does nothing and is not recorded.
    dead: bool,
    log: Vec<Op>,
}

/// A store whose every answer the harness lets go, or does not.
struct Ctl {
    st: Mutex<CtlState>,
    cv: Condvar,
    /// Always locked: where a failing call gets its error from.
    locked: MemoryStore,
}

impl Ctl {
    fn new(kept: &[(String, String)]) -> Arc<Self> {
        let locked = MemoryStore::default();
        locked.lock(true);
        Arc::new(Self {
            st: Mutex::new(CtlState {
                kept: kept.iter().cloned().collect(),
                ..Default::default()
            }),
            cv: Condvar::new(),
            locked,
        })
    }

    fn st(&self) -> std::sync::MutexGuard<'_, CtlState> {
        self.st
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits at the gate, as a slow or locked keyring makes a call wait.
    fn pass(&self) -> std::sync::MutexGuard<'_, CtlState> {
        let mut st = self.st();
        if st.gated && st.permits == 0 {
            st.waiting += 1;
            self.cv.notify_all();
            let (g, _) = self
                .cv
                .wait_timeout_while(st, Duration::from_secs(30), |s| s.gated && s.permits == 0)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st = g;
            st.waiting -= 1;
            self.cv.notify_all();
        }
        if st.gated && st.permits > 0 {
            st.permits -= 1;
        }
        st
    }

    fn finish(&self, mut st: std::sync::MutexGuard<'_, CtlState>, op: Op) {
        st.log.push(op);
        st.done += 1;
        drop(st);
        self.cv.notify_all();
    }

    fn waiting(&self) -> usize {
        self.st().waiting
    }

    /// The program ends with the store not answering: the call waiting at the
    /// gate, if any, comes back with nothing done.
    fn die(&self) {
        let mut st = self.st();
        st.dead = true;
        st.gated = false;
        self.cv.notify_all();
        let _ = self
            .cv
            .wait_timeout_while(st, Duration::from_secs(30), |s| s.waiting > 0)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }

    /// The same store, as the next program finds it: what it keeps and how it
    /// fails, answering.
    fn reborn(&self) -> Arc<Self> {
        let st = self.st();
        let kept: Vec<(String, String)> = st
            .kept
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let next = Ctl::new(&kept);
        {
            let mut n = next.st();
            n.fail_load = st.fail_load;
            n.fail_save = st.fail_save;
            n.fail_forget = st.fail_forget;
        }
        next
    }

    fn set_gate(&self, shut: bool) {
        let mut st = self.st();
        st.gated = shut;
        st.permits = 0;
        self.cv.notify_all();
        if !shut {
            let _ = self
                .cv
                .wait_timeout_while(st, Duration::from_secs(30), |s| s.waiting > 0)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Lets the one call waiting at the gate through, and waits for it.
    fn release_one(&self) {
        let mut st = self.st();
        if !st.gated || st.waiting == 0 {
            return;
        }
        let target = st.done + 1;
        st.permits += 1;
        self.cv.notify_all();
        let _ = self
            .cv
            .wait_timeout_while(st, Duration::from_secs(30), |s| s.done < target)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

impl PasswordStore for Ctl {
    fn accounts(&self) -> Result<Vec<String>, StoreError> {
        let st = self.pass();
        if st.dead {
            return self.locked.accounts();
        }
        // A store that cannot read cannot list either.
        let failed = st.fail_load;
        let kept = st.kept.clone();
        self.finish(
            st,
            Op::List {
                got: if failed { Err(()) } else { Ok(kept.clone()) },
            },
        );
        if failed {
            self.locked.accounts()
        } else {
            Ok(kept.into_keys().collect())
        }
    }
    fn save(&self, who: &str, password: &str) -> Result<(), StoreError> {
        let mut st = self.pass();
        if st.dead {
            return self.locked.save(who, "");
        }
        let failed = st.fail_save;
        if !failed {
            st.kept.insert(who.to_string(), password.to_string());
        }
        self.finish(
            st,
            Op::Save {
                who: who.to_string(),
                password: password.to_string(),
                ok: !failed,
            },
        );
        if failed {
            self.locked.save(who, "")
        } else {
            Ok(())
        }
    }
    fn load(&self, who: &str) -> Result<Option<String>, StoreError> {
        let st = self.pass();
        if st.dead {
            return self.locked.load(who);
        }
        let failed = st.fail_load;
        let got = st.kept.get(who).cloned();
        self.finish(
            st,
            Op::Load {
                who: who.to_string(),
                got: if failed { Err(()) } else { Ok(got.clone()) },
            },
        );
        if failed {
            self.locked.load(who)
        } else {
            Ok(got)
        }
    }
    fn forget(&self, who: &str) -> Result<(), StoreError> {
        let mut st = self.pass();
        if st.dead {
            return self.locked.forget(who);
        }
        let failed = st.fail_forget;
        if !failed {
            st.kept.remove(who);
        }
        self.finish(
            st,
            Op::Forget {
                who: who.to_string(),
                ok: !failed,
            },
        );
        if failed {
            self.locked.forget(who)
        } else {
            Ok(())
        }
    }
}

/// Waits until the store's thread has done everything asked of it so far, or
/// stands at the gate. Every job runs on that one thread in order, so a job
/// put behind the rest and seen to finish means the rest have finished.
fn quiesce(store: &Ctl) {
    if store.waiting() > 0 {
        return;
    }
    let nothing: Arc<dyn PasswordStore> = Arc::new(MemoryStore::default());
    let done = remember::forget(&nothing, String::new(), remember::Note::none());
    let started = Instant::now();
    loop {
        match done.try_recv() {
            Ok(()) | Err(mpsc::TryRecvError::Disconnected) => return,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if store.waiting() > 0 {
            return;
        }
        if started.elapsed() > Duration::from_millis(20) {
            std::thread::sleep(Duration::from_micros(200));
        } else {
            std::thread::yield_now();
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the password store's thread never came back"
        );
    }
}

// ---------------------------------------------------------------------------
// Events: what a player, a store, a zone and the world can do.
// ---------------------------------------------------------------------------

/// One key, as the window would deliver it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum K {
    Ch(char),
    /// A character from a key held down: the OS repeating it.
    ChRep(char),
    /// Backspace; `true` when the OS is repeating a held key.
    Back(bool),
    Tab,
    Down(bool),
    Up(bool),
    Esc,
}

/// Enter in a frame, always its last key.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ent {
    /// Pressed and let go.
    Tap,
    /// Pressed and kept down, until [`Ev::EnterUp`].
    Hold,
    /// The OS repeating an Enter already down.
    Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Click {
    Play,
    Field(Field),
    /// A row of the zone list as it was last drawn.
    Zone(usize),
    Ship,
    Sandbox,
    /// A click that landed on nothing.
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ZoneEv {
    Refuse {
        code: u8,
        redirected: bool,
    },
    Accept {
        code: u8,
        caret: bool,
        redirected: bool,
    },
    /// "No such name; create it?"
    OfferNew,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum VaultAt {
    Ready,
    /// Still being asked for; [`Ev::VaultAnswer`] answers.
    Asking,
    None,
}

/// How the program starts.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Start {
    Plain(VaultAt),
    /// `--server zone --name a`, no password: the form, filled in as the
    /// command line asked, waiting for Enter or Play.
    CommandLine(VaultAt, usize, &'static str),
    /// `--server zone --name a --password x`: straight in, no form.
    Straight(usize, &'static str),
}

#[derive(Clone, Debug, PartialEq)]
enum Ev {
    /// One frame of whichever screen is up, `dt` ms after the last.
    Frame {
        dt: u32,
        keys: Vec<K>,
        enter: Option<Ent>,
        click: Option<Click>,
        /// If this frame plays, the socket cannot be opened.
        no_socket: bool,
    },
    EnterUp,
    /// The mouse wheel over the zone list, by this many rows (as the window's handler does):
    /// it picks a zone with no key and no click.
    Wheel(i32),
    StoreGate(bool),
    StoreRelease,
    /// Bits: 1 reading fails, 2 saving fails, 4 deleting fails.
    StoreFail(u8),
    /// The store says whether it is there.
    VaultAnswer(bool),
    /// Pings re-sort the zone list after it was drawn.
    Resort,
    Zone(ZoneEv),
    /// Leaving the game; `Some(code)` when a redirect followed in the game
    /// ended in a refusal.
    LeaveGame(Option<u8>),
    /// The window is closed, whatever screen is up, and the program started again.
    Kill(Start),
    /// As `Kill`, with the password store not answering until the program has
    /// ended: stuck on an unlock prompt, say, or the program killed.
    Hang(Start),
}

fn show_char(c: char) -> String {
    match c {
        ' ' => "SPACE".into(),
        c if c.is_ascii_graphic() => format!("'{c}'"),
        c => format!("U+{:04X}", c as u32),
    }
}

impl fmt::Display for Ev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ev::Frame {
                dt,
                keys,
                enter,
                click,
                no_socket,
            } => {
                write!(f, "frame +{dt}ms")?;
                if let Some(c) = click {
                    write!(f, ", click {c:?}")?;
                }
                // Runs of one key are written once with a count.
                let mut i = 0;
                while i < keys.len() {
                    let mut n = 1;
                    while i + n < keys.len() && keys[i + n] == keys[i] {
                        n += 1;
                    }
                    let name = match keys[i] {
                        K::Ch(c) => format!("type {}", show_char(c)),
                        K::ChRep(c) => format!("type {} (key held, repeating)", show_char(c)),
                        K::Back(false) => "Backspace".into(),
                        K::Back(true) => "Backspace(repeat)".into(),
                        K::Tab => "Tab".into(),
                        K::Down(false) => "Down".into(),
                        K::Down(true) => "Down(repeat)".into(),
                        K::Up(false) => "Up".into(),
                        K::Up(true) => "Up(repeat)".into(),
                        K::Esc => "Esc".into(),
                    };
                    if n > 1 {
                        write!(f, ", {name} x{n}")?;
                    } else {
                        write!(f, ", {name}")?;
                    }
                    i += n;
                }
                match enter {
                    Some(Ent::Tap) => write!(f, ", Enter")?,
                    Some(Ent::Hold) => write!(f, ", Enter (kept down)")?,
                    Some(Ent::Repeat) => write!(f, ", Enter(repeat)")?,
                    None => {}
                }
                if *no_socket {
                    write!(f, " [a Play here cannot open its socket]")?;
                }
                Ok(())
            }
            Ev::EnterUp => write!(f, "Enter let go"),
            Ev::Wheel(rows) => write!(f, "mouse wheel over the zone list, {rows} row(s)"),
            Ev::StoreGate(true) => write!(f, "store: goes slow (answers held)"),
            Ev::StoreGate(false) => write!(f, "store: answers at once again"),
            Ev::StoreRelease => write!(f, "store: one held answer arrives"),
            Ev::StoreFail(b) => write!(
                f,
                "store: reading {}, saving {}, deleting {}",
                if b & 1 != 0 { "fails" } else { "works" },
                if b & 2 != 0 { "fails" } else { "works" },
                if b & 4 != 0 { "fails" } else { "works" }
            ),
            Ev::VaultAnswer(yes) => write!(
                f,
                "store: says it is {}",
                if *yes { "there" } else { "not there" }
            ),
            Ev::Resort => write!(f, "zone list re-sorted by pings"),
            Ev::Zone(ZoneEv::Refuse { code, redirected }) => write!(
                f,
                "zone: refuses with {code:#04x}{}",
                if *redirected {
                    " (from the server a redirect led to)"
                } else {
                    ""
                }
            ),
            Ev::Zone(ZoneEv::Accept {
                code,
                caret,
                redirected,
            }) => write!(
                f,
                "zone: lets the login in with {code:#04x}{}{}",
                if *caret { ", name shown with ^" } else { "" },
                if *redirected {
                    ", after a redirect"
                } else {
                    ""
                }
            ),
            Ev::Zone(ZoneEv::OfferNew) => write!(f, "zone: unknown name, offers to create it"),
            Ev::Zone(ZoneEv::Timeout) => write!(f, "zone: no answer, the connection times out"),
            Ev::LeaveGame(None) => write!(f, "leave the game"),
            Ev::LeaveGame(Some(code)) => write!(
                f,
                "leave the game: a redirect in the game ended in a refusal {code:#04x}"
            ),
            Ev::Kill(s) => write!(f, "close the window; start again as {s:?}"),
            Ev::Hang(s) => write!(
                f,
                "the store stops answering; close the window; start again as {s:?}"
            ),
        }
    }
}

/// What the store holds before the first start, and how that start is made.
#[derive(Clone, Debug)]
struct Setup {
    kept: Vec<(String, String)>,
    start: Start,
    /// `login.ini` as an earlier run left it: (zone, name).
    file: Option<(String, String)>,
    zones: Vec<String>,
}

// ---------------------------------------------------------------------------
// The model: what is in the password box and why, from events alone.
// ---------------------------------------------------------------------------

/// What the box's content is.
#[derive(Clone, Debug, PartialEq)]
enum Kind {
    /// Empty and not touched by the player for this name.
    Fresh,
    /// The player's: typed, or cleared.
    Player,
    /// The saved password for `acct`, untouched. `exact` unless it was longer
    /// than a login carries and was cut to fit.
    Saved { acct: String, exact: bool },
    /// What a login sent, back with the form, or the command line's:
    /// untouched; the first key replaces it; it leaves with its name and zone.
    Returned { acct: String },
}

#[derive(Clone, Debug)]
struct Pending {
    acct: Option<String>,
}

/// A password a zone refused as wrong.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Refusal {
    acct: String,
    password: String,
    redirected: bool,
    saved_untouched: bool,
}

/// A deletion of a name, as the store's record shows it ([`Model::forget_job`]).
#[derive(Clone, Debug)]
struct ForgetJob {
    who: String,
    /// The name's own entry went, so a listing follows.
    own_gone: bool,
    listed: bool,
    failed: bool,
}

#[derive(Clone, Debug)]
struct Model {
    name: String,
    server: String,
    pw: String,
    kind: Kind,
    /// Names the player has put a key in the box for on this run's form, in
    /// any zone, and not saved since: the store never fills the box for them.
    typed_in: BTreeSet<String>,
    /// A login with this name got in with Remember ticked and a
    /// checked password: once the store has saved it, it comes off
    /// `typed_in`. A key into the box for it first cancels that.
    reopen_on_save: Option<String>,
    /// Refused as wrong on this run's form, and not let in since.
    closed: BTreeSet<String>,
    /// What the store was seen to answer since the form last appeared.
    answers: BTreeMap<String, Option<String>>,
    pending: Option<Pending>,
    screen_since: Instant,
    /// Deletions a click or Space on Remember allows.
    allowed_forgets: Vec<String>,
    /// Deletions I4 requires.
    owed_forgets: Vec<String>,
    /// The account whose password a login just let in is being saved: it is
    /// the saved password only once the store has saved it.
    unconfirmed_save: Option<String>,
    /// A form frame has run since the last was owed.
    framed_since_owed: bool,
    expect_save: VecDeque<(String, String)>,
    refused: BTreeSet<Refusal>,
    log_seen: usize,
    /// The name whose own entry the store has just deleted: the listing that
    /// follows is that deletion's, which takes the name's older entries too.
    forgot_name: Option<String>,
    /// Names whose saved password the store would not delete, as
    /// `login.ini` keeps them across starts: never filled, and deleted again
    /// at the first form with a store.
    delete_owed: BTreeSet<String>,
    /// The deletion of a name the store is doing now: its own entry, then
    /// the listing, then its older entries. Whether any part failed decides
    /// whether the delete is owed.
    forget_job: Option<ForgetJob>,
    /// The store's next listing is the start's adopting of older entries:
    /// it is the first job once the store is found.
    adopt_next: bool,
    /// Older entries a refusal as wrong allows deleted: they hold the
    /// password refused for their name.
    older_may_go: BTreeSet<String>,
    /// Owed deletes this start has not asked for again yet.
    retry_due: BTreeSet<String>,
    /// Names this start may ask the store to delete again, and need not: a
    /// program before ended with a delete of them on its way, or a check the
    /// model cannot place, which the form noted as owed before asking, and
    /// the note is still in `login.ini`.
    may_retry: BTreeSet<String>,
    may_retry_next: BTreeSet<String>,
    /// The program is ending with the store not answering: what it would
    /// still have done is not held to the invariants.
    hanging: bool,
    /// A form frame has run with a store since this start.
    framed_with_store: bool,
    /// Older entries (a name in a zone) whose deletion a listing has allowed:
    /// adopted, replaced by the name's own, or their name deleted.
    older_goes: BTreeSet<String>,
    /// Saves adopting older entries is to make: (name, password).
    adopt_saves: Vec<(String, String)>,
    /// A refusal's check -- delete the saved password if it is the one
    /// refused -- not yet handed to the store.
    check_pending: Option<Check>,
    /// Checks handed to the store, in the order it runs them. One the store
    /// could not make is owed.
    checks_out: Vec<Check>,
    /// The check looking at its name's older entries: one that will not
    /// list, read or go makes it owed, and those holding its password may go,
    /// whatever the player has typed since.
    older_check: Option<Check>,
}

/// A refusal's check, as the form hands it to the store
/// (`remember::forget_if_refused`).
#[derive(Clone, Debug)]
struct Check {
    name: String,
    password: String,
    /// A read of the name's entry was seen to fail, or to succeed, since the
    /// check was handed over.
    failed: bool,
    read: bool,
    /// The read found a saved password of the name's own: an older entry
    /// that will not list, read or go cannot be adopted over it, so the
    /// check is not owed for one.
    own: bool,
    /// The refusal allowed a delete as well, and the model cannot tell which
    /// of the two the form asked for: a delete of the name that goes through
    /// before the check reads anything was this request, and ends it.
    or_delete: bool,
}

/// Whether `login.ini` notes a delete owed for `who`.
fn owed_in_file(file: &std::path::Path, who: &str) -> bool {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .any(|l| {
            l.split_once('=')
                .is_some_and(|(k, v)| k.trim() == "delete owed" && v.trim() == who)
        })
}

fn acct(name: &str, server: &str) -> Option<String> {
    (!name.trim().is_empty() && server.contains(':')).then(|| entry(name, server))
}

fn entry(name: &str, server: &str) -> String {
    format!("{}@{}", name.trim().to_lowercase(), server.trim())
}

/// The store's entry for a name: one saved password for each name, offered
/// in every zone. Never one with a `:`, which no name a zone takes has.
fn key(name: &str) -> Option<String> {
    let name = name.trim().to_lowercase();
    (!name.is_empty() && !name.contains(':')).then_some(name)
}

/// The store's entry for the name in a name and zone. The name ends at the
/// first `@`: no name the model types has one ([`NAME_KEYS`]), while a zone
/// may ([`ZONE_KEYS`]).
fn key_of(place: &str) -> Option<String> {
    place.split_once('@').and_then(|(name, _)| key(name))
}

/// The name an older version's entry (a name in a zone) was kept for.
fn older_name(entry: &str) -> Option<String> {
    entry
        .rsplit_once('@')
        .filter(|(_, zone)| zone.contains(':'))
        .and_then(|(name, _)| key(name))
}

fn push(s: &mut String, c: char, max: usize) {
    if !c.is_control() && s.chars().count() < max {
        s.push(c);
    }
}

const LINES: [Field; 6] = [
    Field::Name,
    Field::Password,
    Field::Arena,
    Field::Server,
    Field::Ship,
    Field::Zones,
];
const LINES_WITH_REMEMBER: [Field; 7] = [
    Field::Name,
    Field::Password,
    Field::Remember,
    Field::Arena,
    Field::Server,
    Field::Ship,
    Field::Zones,
];

fn lines(vault: bool) -> &'static [Field] {
    if vault { &LINES_WITH_REMEMBER } else { &LINES }
}

/// What the player sees besides the text: where the cursor is, which row of
/// the list is lit.
#[derive(Clone, Copy)]
struct Vis {
    focus: Field,
    selected: usize,
    toggled: bool,
    /// Whether Remember is ticked, as the frame's keys and clicks leave it.
    remember: bool,
}

struct Seen<'a> {
    vault: bool,
    zones: &'a [String],
    drawn: &'a [(usize, String)],
}

impl Model {
    /// The deletion under way is over, unless `op` is the next part of it:
    /// owed if any part failed, no longer owed if none did.
    fn end_forget_job(&mut self, op: Option<&Op>) {
        let Some(job) = &self.forget_job else {
            return;
        };
        let part = match op {
            Some(Op::List { .. }) => job.own_gone && !job.listed,
            Some(Op::Forget { who, .. }) => {
                job.listed && older_name(who).as_deref() == Some(job.who.as_str())
            }
            _ => false,
        };
        if part {
            return;
        }
        let job = self.forget_job.take().expect("a job");
        if job.failed {
            self.delete_owed.insert(job.who);
        } else {
            self.delete_owed.remove(&job.who);
        }
    }

    /// The store listed its entries, holding `kept`. Following the deletion
    /// of `deleting`'s own entry, the listing is that deletion's: the name's
    /// older entries go too. Otherwise it is a start's adopting: a name with
    /// an entry of its own loses its older ones; a name without takes theirs
    /// when they all hold one password, and they go; when they differ, they
    /// all stay.
    fn listed(&mut self, kept: &BTreeMap<String, String>, deleting: Option<&str>) {
        let mut older: BTreeMap<String, Vec<(&String, &String)>> = BTreeMap::new();
        for (e, p) in kept {
            if let Some(n) = older_name(e) {
                older.entry(n).or_default().push((e, p));
            }
        }
        for (n, entries) in older {
            let goes = match deleting {
                Some(d) => d == n,
                None if kept.contains_key(&n) => true,
                None => {
                    let one = entries[0].1;
                    let agree = entries.iter().all(|(_, p)| *p == one);
                    if agree {
                        self.adopt_saves.push((n.clone(), one.clone()));
                    }
                    agree
                }
            };
            if goes {
                self.older_goes
                    .extend(entries.into_iter().map(|(e, _)| e.clone()));
            }
        }
    }

    /// A listing after a refusal as wrong of a typed password: the older
    /// entries holding a password refused for their name may go.
    fn refused_older(&mut self, kept: &BTreeMap<String, String>) {
        let check = self.older_check.clone();
        for (e, p) in kept {
            let Some(n) = older_name(e) else {
                continue;
            };
            let holds = |pw: &str| p.chars().take(BOX_MAX).eq(pw.chars());
            if self
                .refused
                .iter()
                .any(|r| r.acct == n && !r.redirected && holds(&r.password))
                || check
                    .as_ref()
                    .is_some_and(|c| c.name == n && holds(&c.password))
            {
                self.older_may_go.insert(e.clone());
            }
        }
    }

    /// Adopting `name`'s older entries failed: they all stay.
    fn older_stay(&mut self, name: &str) {
        self.older_goes
            .retain(|e| older_name(e).as_deref() != Some(name));
        self.adopt_saves.retain(|(w, _)| w != name);
    }

    /// The name and zone: what a password in the box belongs to.
    fn acct(&self) -> Option<String> {
        acct(&self.name, &self.server)
    }

    /// The store's entry for the name on the form, once a zone is picked: what
    /// the store, a cleared box, a refusal and the tick are kept by.
    fn key(&self) -> Option<String> {
        if !self.server.contains(':') {
            return None;
        }
        key(&self.name)
    }

    /// The name or zone may have changed: an untouched password for another
    /// name and zone leaves.
    fn follow(&mut self) {
        let a = self.acct();
        if let Kind::Saved { acct, .. } | Kind::Returned { acct } = &self.kind
            && Some(acct) != a.as_ref()
        {
            self.pw.clear();
            self.kind = Kind::Fresh;
        }
    }

    /// The saved password the store may put in the box now, if any.
    fn may_fill(&self, vault: bool) -> Option<String> {
        let a = self.key()?;
        if !vault
            || !self.pw.is_empty()
            || self.typed_in.contains(&a)
            || self.closed.contains(&a)
            || self.delete_owed.contains(&a)
        {
            return None;
        }
        self.answers.get(&a).cloned().flatten()
    }

    fn fill(&mut self, saved: &str) {
        let a = self.acct().unwrap_or_default();
        self.pw = saved.chars().take(BOX_MAX).collect();
        self.kind = Kind::Saved {
            acct: a,
            exact: saved.chars().count() <= BOX_MAX,
        };
    }

    /// The box is the player's for `a` from now on.
    fn typed_in_for(&mut self, a: String) {
        if self.reopen_on_save.as_ref() == Some(&a) {
            self.reopen_on_save = None;
        }
        self.typed_in.insert(a);
    }

    /// A key into the password box: `Some` a character, `None` Backspace.
    fn password_key(&mut self, c: Option<char>) {
        // What the player types after a refusal is a new try and theirs to
        // make, the same password again included.
        if let Some(a) = self.key() {
            self.refused.retain(|r| r.acct != a);
            self.typed_in_for(a);
        }
        // An untouched password wiped by this key is the player's for its
        // own name too, which may no longer be the one named.
        let untouched = match &self.kind {
            Kind::Saved { acct, .. } | Kind::Returned { acct } => Some(acct.clone()),
            Kind::Fresh | Kind::Player => None,
        };
        if let Some(a) = untouched.as_deref().and_then(key_of) {
            self.typed_in_for(a);
        }
        let untouched = untouched.is_some();
        self.kind = Kind::Player;
        if untouched {
            self.pw.clear();
            if c.is_none() {
                return;
            }
        }
        match c {
            Some(c) => push(&mut self.pw, c, BOX_MAX),
            None => {
                self.pw.pop();
            }
        }
    }

    /// Whether a Play now has a name, zone and password a zone can receive.
    fn sendable(&self) -> bool {
        let name = self.name.trim();
        !self.pw.is_empty()
            && !self.pw.starts_with('\0')
            && !self.pw.chars().all(|c| c == ' ')
            && self.server.trim().contains(':')
            && !name.is_empty()
            && name.chars().count() <= NAME_MAX
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            && !name.contains(':')
            && oss_session::windows_1252::encode(name).is_ok()
            && oss_session::windows_1252::encode(&self.pw).is_ok()
    }

    fn toggle(&mut self, v: &mut Vis) {
        v.toggled = true;
        v.remember = !v.remember;
        if v.remember {
            return;
        }
        if let Some(a) = key(&self.name) {
            self.allowed_forgets.push(a);
        }
        // Unticking deletes the saved password, so what the box holds is no
        // longer it: still untouched, but a later refusal of it has nothing
        // saved to delete.
        if let Kind::Saved { acct, .. } = &self.kind {
            self.kind = Kind::Returned { acct: acct.clone() };
        }
    }

    /// One frame's click and keys, in the order the screen takes them.
    fn apply(&mut self, v: &mut Vis, seen: &Seen<'_>, keys: &[K], click: Option<Click>) {
        let fields = lines(seen.vault);
        match click {
            Some(Click::Field(f)) => {
                if fields.contains(&f) {
                    v.focus = f;
                }
                if f == Field::Remember && seen.vault {
                    self.toggle(v);
                }
            }
            Some(Click::Zone(row)) => {
                if let Some((_, address)) = seen.drawn.iter().find(|(i, _)| *i == row) {
                    if let Some(at) = seen.zones.iter().position(|z| z == address) {
                        v.selected = at;
                    }
                    v.focus = Field::Zones;
                    self.server.clone_from(address);
                }
            }
            Some(Click::Ship) => v.focus = Field::Ship,
            // A click on Sandbox is a choice: the frame's keys go nowhere.
            Some(Click::Sandbox) => return,
            Some(Click::Play) | Some(Click::Nothing) | None => {}
        }
        // With the cursor on the list and no click, Up and Down walk it and
        // the Zone field follows.
        if matches!(click, None | Some(Click::Nothing)) && v.focus == Field::Zones {
            let mut walked = false;
            for k in keys {
                match k {
                    K::Down(_) => {
                        walked = true;
                        v.selected = (v.selected + 1).min(seen.zones.len().saturating_sub(1));
                    }
                    K::Up(_) => {
                        walked = true;
                        v.selected = v.selected.saturating_sub(1);
                    }
                    K::Esc => break,
                    _ => {}
                }
            }
            if walked && let Some(z) = seen.zones.get(v.selected) {
                self.server.clone_from(z);
            }
        }
        for k in keys {
            match *k {
                K::Ch(c) | K::ChRep(c) => match v.focus {
                    Field::Name => push(&mut self.name, c, NAME_MAX),
                    Field::Server => push(&mut self.server, c, FIELD_MAX),
                    Field::Password => {
                        if !c.is_control() {
                            self.password_key(Some(c));
                        }
                    }
                    // Space ticks and unticks; a Space the OS repeats does not.
                    Field::Remember if c == ' ' && seen.vault && matches!(k, K::Ch(_)) => {
                        self.toggle(v);
                    }
                    _ => {}
                },
                K::Back(_) => match v.focus {
                    Field::Name => {
                        self.name.pop();
                    }
                    Field::Server => {
                        self.server.pop();
                    }
                    Field::Password => self.password_key(None),
                    _ => {}
                },
                K::Tab => {
                    let i = fields.iter().position(|f| *f == v.focus).unwrap_or(0);
                    v.focus = fields[(i + 1) % fields.len()];
                }
                K::Down(_) | K::Up(_) => {
                    // Off the list these move the cursor. The generator only
                    // presses them on the list, alone.
                    if v.focus != Field::Zones && v.focus != Field::Ship {
                        let i = fields.iter().position(|f| *f == v.focus).unwrap_or(0);
                        let n = fields.len();
                        v.focus = if matches!(k, K::Down(_)) {
                            fields[(i + 1) % n]
                        } else {
                            fields[(i + n - 1) % n]
                        };
                    }
                }
                K::Esc => break,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The world: the real parts, wired as `App::frame` wires them.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Viol {
    class: String,
    msg: String,
}

fn viol<T>(class: impl Into<String>, msg: impl Into<String>) -> Result<T, Viol> {
    Err(Viol {
        class: class.into(),
        msg: msg.into(),
    })
}

/// What a login carried, kept while the zone answers.
#[derive(Clone, Debug)]
struct Sent {
    opts: ServerOptions,
    /// The name and zone it went to.
    acct: String,
    /// The store's entry for its name.
    key: Option<String>,
}

struct Conn {
    /// `None` for a straight-in start, which had no form.
    sent: Option<Sent>,
    prompt: Option<Prompt>,
    prompt_seen: Option<Instant>,
    guard: EnterGuard,
    created: bool,
    net: Option<Online>,
}

enum Scr {
    Form,
    Connecting(Box<Conn>),
    Game {
        /// `None` for a straight-in start: the form is made on the way back.
        straight: Option<(usize, &'static str)>,
    },
}

#[derive(Default, Clone, Debug)]
struct Stats {
    steps: u64,
    form_frames: u64,
    plays: u64,
    connects: u64,
    held_plays_sent: u64,
    /// Logins from a form the command line filled in with no password, each
    /// after an Enter or a click on Play.
    command_line_plays: u64,
    /// Refusal checks whose name the store was seen both to read and to fail
    /// to read, from a lookup still on its way: `login.ini` says which.
    mixed_checks: u64,
    fills: u64,
    refused_wrong: u64,
    refused_other: u64,
    accepted: u64,
    saves: u64,
    forgets: u64,
    restarts: u64,
    /// Ends with the password store not answering.
    hangs: u64,
    new_names_made: u64,
    wire_logins: u64,
}

impl Stats {
    fn add(&mut self, o: &Stats) {
        self.steps += o.steps;
        self.form_frames += o.form_frames;
        self.plays += o.plays;
        self.connects += o.connects;
        self.held_plays_sent += o.held_plays_sent;
        self.command_line_plays += o.command_line_plays;
        self.mixed_checks += o.mixed_checks;
        self.fills += o.fills;
        self.refused_wrong += o.refused_wrong;
        self.refused_other += o.refused_other;
        self.accepted += o.accepted;
        self.saves += o.saves;
        self.forgets += o.forgets;
        self.restarts += o.restarts;
        self.hangs += o.hangs;
        self.new_names_made += o.new_names_made;
        self.wire_logins += o.wire_logins;
    }
}

static FILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct World {
    login: Login,
    recall: Recall,
    browser: crate::game::zones::ZoneBrowser,
    hold: Option<Hold>,
    /// The form on screen is the one a command line with no password opened.
    command_line_form: bool,
    guard: EnterGuard,
    vault: Vault,
    vault_answer: Option<mpsc::Sender<Option<Arc<dyn PasswordStore>>>>,
    store: Arc<Ctl>,
    now: Instant,
    scr: Scr,
    enter_down: bool,
    drawn: Vec<(usize, String)>,
    file: PathBuf,
    zones: Vec<String>,
    m: Model,
    stats: Stats,
    wire: Option<Wire>,
}

impl Drop for World {
    fn drop(&mut self) {
        // The store's one thread serves every case: nothing may be left at the gate.
        self.store.set_gate(false);
        quiesce(&self.store);
        let _ = std::fs::remove_file(&self.file);
    }
}

fn zone_info(address: &str) -> ZoneInfo {
    ZoneInfo {
        name: address.into(),
        description: String::new(),
        address: address.into(),
        players: 0,
        ping_ms: None,
    }
}

fn stroke(k: K) -> Stroke {
    match k {
        K::Ch(' ') => Stroke::press(KeyCode::Space).typing(' '),
        K::Ch(c) => Stroke::text(c),
        K::ChRep(' ') => Stroke::press(KeyCode::Space).typing(' ').repeated(true),
        K::ChRep(c) => Stroke::press(KeyCode::KeyX).typing(c).repeated(true),
        K::Back(r) => Stroke::press(KeyCode::Backspace)
            .typing('\u{8}')
            .repeated(r),
        K::Tab => Stroke::press(KeyCode::Tab).typing('\t'),
        K::Down(r) => Stroke::press(KeyCode::ArrowDown).repeated(r),
        K::Up(r) => Stroke::press(KeyCode::ArrowUp).repeated(r),
        K::Esc => Stroke::press(KeyCode::Escape),
    }
}

fn base_options() -> ServerOptions {
    Login::default().into_base()
}

impl World {
    fn new(setup: &Setup, wire: Option<Wire>) -> Self {
        let dir = std::env::var_os("OSS_ADV_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let n = FILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = dir.join(format!(
            "oss-login-adversarial-{}-{n}.ini",
            std::process::id()
        ));
        if let Some((server, name)) = &setup.file {
            let _ = std::fs::write(&file, format!("server = {server}\nname = {name}\n"));
        }
        let store = Ctl::new(&setup.kept);
        let now = Instant::now();
        let mut browser = crate::game::zones::ZoneBrowser::open(&[]);
        browser.zones = setup.zones.iter().map(|z| zone_info(z)).collect();
        let mut w = Self {
            login: Login::default(),
            recall: Recall::default(),
            browser,
            hold: None,
            command_line_form: false,
            guard: EnterGuard::default(),
            vault: Vault::None,
            vault_answer: None,
            store,
            now,
            scr: Scr::Form,
            enter_down: false,
            drawn: Vec::new(),
            file,
            zones: setup.zones.clone(),
            m: Model {
                name: String::new(),
                server: String::new(),
                pw: String::new(),
                kind: Kind::Fresh,
                typed_in: BTreeSet::new(),
                reopen_on_save: None,
                closed: BTreeSet::new(),
                answers: BTreeMap::new(),
                pending: None,
                screen_since: now,
                allowed_forgets: Vec::new(),
                owed_forgets: Vec::new(),
                unconfirmed_save: None,
                framed_since_owed: false,
                expect_save: VecDeque::new(),
                refused: BTreeSet::new(),
                log_seen: 0,
                forgot_name: None,
                delete_owed: BTreeSet::new(),
                forget_job: None,
                adopt_next: false,
                older_may_go: BTreeSet::new(),
                retry_due: BTreeSet::new(),
                may_retry: BTreeSet::new(),
                may_retry_next: BTreeSet::new(),
                hanging: false,
                framed_with_store: false,
                older_goes: BTreeSet::new(),
                adopt_saves: Vec::new(),
                check_pending: None,
                checks_out: Vec::new(),
                older_check: None,
            },
            stats: Stats::default(),
            wire,
        };
        w.start(setup.start);
        w
    }

    fn dyn_store(&self) -> Arc<dyn PasswordStore> {
        self.store.clone()
    }

    /// As `hand_deletes_to_the_store`: once the vault has answered, a
    /// refusal's check goes to the store, and with no store it is owed.
    fn handed_over(&mut self) {
        if matches!(self.vault, Vault::Asking(..)) {
            return;
        }
        if let Some(c) = self.m.check_pending.take() {
            if self.vault.store().is_some() {
                self.m.checks_out.push(c);
            } else {
                self.m.delete_owed.insert(c.name);
            }
        }
    }

    /// The program starts: `App::resumed`, `Mode::Login`, or
    /// `Mode::Zone`.
    fn start(&mut self, start: Start) {
        let vault_at = match start {
            Start::Plain(v) | Start::CommandLine(v, ..) => v,
            Start::Straight(..) => VaultAt::Ready,
        };
        self.vault_answer = None;
        self.vault = match vault_at {
            VaultAt::Ready => Vault::ready(self.dyn_store()),
            VaultAt::None => Vault::None,
            VaultAt::Asking => {
                let (tx, rx) = mpsc::channel();
                self.vault_answer = Some(tx);
                // Started a day ahead, so the real clock never reaches its
                // give-up time: the model runs on simulated time, and a case
                // slowed by a loaded machine must not end differently.
                Vault::Asking(rx, Instant::now() + Duration::from_secs(24 * 3600))
            }
        };
        self.enter_down = false;
        self.recall = Recall::default();
        self.hold = None;
        self.command_line_form = false;
        self.browser.selected = 0;
        self.drawn.clear();
        self.guard = EnterGuard::new(self.now, false);
        self.m.closed.clear();
        self.m.typed_in.clear();
        self.m.reopen_on_save = None;
        self.m.answers.clear();
        self.m.pending = None;
        self.m.screen_since = self.now;
        self.m.allowed_forgets.clear();
        self.m.unconfirmed_save = None;
        self.m.retry_due = self.m.delete_owed.clone();
        // A name noted and never answered stays one the client may ask again
        // for as long as its note is in `login.ini`: a start with no store
        // leaves the note for a later one.
        let carried: Vec<String> = std::mem::take(&mut self.m.may_retry)
            .into_iter()
            .filter(|w| owed_in_file(&self.file, w))
            .collect();
        self.m.may_retry = std::mem::take(&mut self.m.may_retry_next);
        self.m.may_retry.extend(carried);
        self.m.adopt_next = matches!(vault_at, VaultAt::Ready);
        self.m.framed_with_store = false;
        self.m.check_pending = None;
        self.m.checks_out.clear();
        self.m.older_check = None;
        match start {
            Start::Plain(_) => {
                self.login = Login::load(Some(&self.file), None, Box::new(base_options()));
                self.scr = Scr::Form;
            }
            Start::CommandLine(_, zone, name) => {
                let mut z = base_options();
                z.server = self.zones[zone % self.zones.len()].clone();
                z.name = name.into();
                let z = Box::new(z);
                self.login = Login::load(Some(&self.file), None, z.clone());
                // As `App` lays it out: no Play is made for it, and nothing
                // goes until the player presses Enter or clicks Play.
                self.login.as_command_line(&z);
                self.command_line_form = true;
                self.scr = Scr::Form;
            }
            Start::Straight(zone, name) => {
                // Straight in with the command line's password: no form until
                // the game is left. Taken here as let in.
                self.login = Login::default();
                self.scr = Scr::Game {
                    straight: Some((zone, name)),
                };
            }
        }
        self.sync_model_to_form();
    }

    /// A new form has been read from the file: the model takes what it shows.
    fn sync_model_to_form(&mut self) {
        self.m.name.clone_from(&self.login.name);
        self.m.server.clone_from(&self.login.server);
        self.m.pw.clone_from(&self.login.password);
        self.m.kind = match (self.m.pw.is_empty(), self.m.acct()) {
            (true, _) => Kind::Fresh,
            (false, Some(a)) => Kind::Returned { acct: a },
            (false, None) => Kind::Player,
        };
    }

    fn on_form(&self) -> bool {
        matches!(self.scr, Scr::Form)
    }

    // -- the store's record ------------------------------------------------

    /// Reads what the store has done since last looked, and holds it to I4,
    /// I5 and I8.
    fn absorb(&mut self) -> Result<(), Viol> {
        quiesce(&self.store);
        let (ops, blocked): (Vec<Op>, bool) = {
            let st = self.store.st();
            (st.log[self.m.log_seen..].to_vec(), st.waiting > 0)
        };
        self.m.log_seen += ops.len();
        for op in ops {
            self.m.end_forget_job(Some(&op));
            match op {
                Op::Load { who, got } => {
                    // A refusal's check that cannot read the name's entry is
                    // owed, in order with the rest: a save that follows ends it.
                    // Each read is the first of that name's checks not yet
                    // seen to read, or, with none left, a lookup's.
                    let at = self
                        .m
                        .checks_out
                        .iter()
                        .position(|c| c.name == who && !c.failed && !c.read)
                        .or_else(|| self.m.checks_out.iter().rposition(|c| c.name == who));
                    if let Some(c) = at.map(|i| &mut self.m.checks_out[i]) {
                        if let Ok(own) = &got {
                            c.read = true;
                            c.own = own.is_some();
                            self.m.older_check = Some(c.clone());
                        } else {
                            c.failed = true;
                            self.m.delete_owed.insert(who.clone());
                        }
                    }
                    match got {
                        Ok(v) => {
                            self.m.answers.insert(who, v);
                        }
                        // Adopting a name's older entries stops at one it
                        // cannot read, and leaves them all; a refusal's check
                        // that cannot read one is owed.
                        Err(()) => {
                            if let Some(n) = older_name(&who) {
                                if self
                                    .m
                                    .older_check
                                    .as_ref()
                                    .is_some_and(|c| c.name == n && !c.own)
                                {
                                    self.m.delete_owed.insert(n.clone());
                                }
                                self.m.older_stay(&n);
                            }
                        }
                    }
                }
                Op::List { got } => {
                    // A deletion that cannot list may leave older entries for
                    // a later start to adopt: it is owed.
                    if let Some(job) = &mut self.m.forget_job {
                        job.listed = true;
                        job.failed |= got.is_err();
                    }
                    let deleting = self.m.forgot_name.take();
                    let adopting = deleting.is_none() && std::mem::take(&mut self.m.adopt_next);
                    // A refusal's check that cannot list is owed.
                    if got.is_err()
                        && deleting.is_none()
                        && !adopting
                        && let Some(c) = &self.m.older_check
                        && !c.own
                    {
                        self.m.delete_owed.insert(c.name.clone());
                    }
                    if let Ok(kept) = got {
                        if deleting.is_some() || adopting {
                            self.m.listed(&kept, deleting.as_deref());
                        } else {
                            self.m.refused_older(&kept);
                        }
                    }
                }
                Op::Save { who, password, ok } => {
                    self.stats.saves += 1;
                    if let Some(i) = self
                        .m
                        .adopt_saves
                        .iter()
                        .position(|(w, p)| *w == who && *p == password)
                    {
                        self.m.adopt_saves.remove(i);
                        if !ok {
                            self.m.older_stay(&who);
                        }
                        continue;
                    }
                    // A password saved after a login with the name got in
                    // replaces the one a delete was owed for: none is owed.
                    if ok {
                        self.m.delete_owed.remove(&who);
                        self.m.retry_due.remove(&who);
                    }
                    // Saved, a box the player cleared is open to the store
                    // again; refused, it stays the player's.
                    if self.m.reopen_on_save.as_ref() == Some(&who) {
                        self.m.reopen_on_save = None;
                        if ok {
                            self.m.typed_in.remove(&who);
                        }
                    }
                    // A save the store refused leaves the box holding what was
                    // sent, not the saved password.
                    if self.m.unconfirmed_save.as_ref() == Some(&who) {
                        self.m.unconfirmed_save = None;
                        if !ok
                            && let Kind::Saved { acct, .. } = &self.m.kind
                            && key_of(acct).as_ref() == Some(&who)
                        {
                            self.m.kind = Kind::Returned { acct: acct.clone() };
                        }
                    }
                    match self.m.expect_save.pop_front() {
                        Some((w, p)) if w == who && p == password => {}
                        other => {
                            return viol(
                                "I5",
                                format!(
                                    "a password was saved for {who} ({:?}) that no accepted, \
                                     checked login with Remember ticked accounts for (expected: \
                                     {other:?})",
                                    password
                                ),
                            );
                        }
                    }
                }
                Op::Forget { who, ok } => {
                    self.stats.forgets += 1;
                    self.m.answers.remove(&who);
                    if let Some(n) = older_name(&who) {
                        if !ok && let Some(job) = &mut self.m.forget_job {
                            job.failed = true;
                        }
                        if !ok
                            && self
                                .m
                                .older_check
                                .as_ref()
                                .is_some_and(|c| c.name == n && !c.own)
                        {
                            self.m.delete_owed.insert(n);
                        }
                        if !self.m.older_goes.remove(&who) && !self.m.older_may_go.remove(&who) {
                            return viol(
                                "I9",
                                format!(
                                    "the entry an older version kept for {who} was deleted, and \
                                     neither adopting it, a saved password for its name, nor \
                                     deleting its name asked for that"
                                ),
                            );
                        }
                        continue;
                    }
                    if let Some(i) = self.m.owed_forgets.iter().position(|w| *w == who) {
                        self.m.owed_forgets.remove(i);
                    } else if self.m.retry_due.contains(&who) {
                        // The start's retry of an owed delete, matched before
                        // an untick's: both may come on the first frame, and
                        // the retry must not use the untick's allowance.
                    } else if self.m.may_retry.remove(&who) {
                        // A delete the program before noted and never had
                        // answered, asked again.
                    } else if let Some(i) = self.m.allowed_forgets.iter().position(|w| *w == who) {
                        self.m.allowed_forgets.remove(i);
                        if ok
                            && let Some(c) =
                                self.m.checks_out.iter().position(|c| {
                                    c.name == who && c.or_delete && !c.read && !c.failed
                                })
                        {
                            self.m.checks_out.remove(c);
                        }
                    } else if self.m.delete_owed.contains(&who) {
                        // A delete the store refused before, asked again.
                    } else {
                        return viol(
                            "I8",
                            format!(
                                "the saved password for {who} was deleted, and neither an untick, \
                                 a refusal of it as wrong, nor a delete the store refused before \
                                 asked for that"
                            ),
                        );
                    }
                    self.m.retry_due.remove(&who);
                    self.m.forget_job = Some(ForgetJob {
                        who: who.clone(),
                        own_gone: ok,
                        listed: false,
                        failed: !ok,
                    });
                    if ok {
                        self.m.forgot_name = Some(who);
                    }
                }
            }
        }
        if !blocked {
            // A delete the program ended in the middle of was owed, if it
            // failed there, and the model cannot tell where it was.
            if self.m.hanging
                && let Some(job) = &self.m.forget_job
            {
                self.m.may_retry_next.insert(job.who.clone());
            }
            self.m.end_forget_job(None);
            self.m.older_may_go.clear();
            // Every check handed over has run. One whose name was both read
            // and not read -- a lookup on its way read it too, as the store
            // failed or recovered -- is as `login.ini` says.
            for c in std::mem::take(&mut self.m.checks_out) {
                let a = c.name.clone();
                if self.m.hanging {
                    match (c.failed, c.read) {
                        (true, _) => {}
                        // Never begun: noted, and never settled.
                        (false, false) => {
                            self.m.delete_owed.insert(a);
                        }
                        // Begun and perhaps ended part-way, or a lookup's
                        // read taken for its: owed, or not.
                        (false, true) => {
                            self.m.may_retry_next.insert(a);
                        }
                    }
                    continue;
                }
                match (c.failed, c.read) {
                    (true, false) | (false, true) => {}
                    (true, true) => {
                        self.stats.mixed_checks += 1;
                        if owed_in_file(&self.file, &a) {
                            self.m.delete_owed.insert(a);
                        } else {
                            self.m.delete_owed.remove(&a);
                        }
                    }
                    (false, false) => self.m.checks_out.push(c),
                }
            }
            self.m.older_check = None;
            if self.m.hanging {
                return Ok(());
            }
            if self.on_form()
                && self.m.framed_with_store
                && let Some(w) = self.m.retry_due.first()
            {
                return viol(
                    "I4/owed",
                    format!(
                        "the store would not delete the saved password for {w} before, and \
                         this start's form did not ask it again"
                    ),
                );
            }
            if let Some(e) = self.m.older_goes.pop_first() {
                return viol(
                    "I9",
                    format!(
                        "the entry an older version kept for {e} was left, after a start or a \
                         deletion of its name that should have taken it"
                    ),
                );
            }
            if let Some((w, _)) = self.m.adopt_saves.pop() {
                return viol(
                    "I9",
                    format!(
                        "every entry an older version kept for {w} held one password and {w} \
                         had none of its own, and that password was not adopted"
                    ),
                );
            }
            if let Some((w, _)) = self.m.expect_save.front() {
                return viol(
                    "L2",
                    format!("Remember was ticked and the zone let {w} in, but nothing was saved"),
                );
            }
            if self.on_form()
                && self.m.framed_since_owed
                && self.vault.store().is_some()
                && let Some(w) = self.m.owed_forgets.first()
            {
                return viol(
                    "I4",
                    format!(
                        "the saved password for {w} was refused as wrong, untouched, by the zone \
                         picked, and was not deleted"
                    ),
                );
            }
        }
        Ok(())
    }

    // -- the form ------------------------------------------------------------

    fn form_frame(
        &mut self,
        keys: &[K],
        enter: Option<Ent>,
        click: Option<Click>,
        no_socket: bool,
    ) -> Result<(), Viol> {
        self.stats.form_frames += 1;
        let mut strokes: Vec<Stroke> = keys.iter().map(|k| stroke(*k)).collect();
        let mut enter_pressed = false;
        match enter {
            Some(Ent::Tap | Ent::Hold) if !self.enter_down => {
                strokes.push(Stroke::press(KeyCode::Enter).typing('\r'));
                self.enter_down = true;
                enter_pressed = true;
            }
            Some(_) => strokes.push(Stroke::press(KeyCode::Enter).typing('\r').repeated(true)),
            None => {}
        }
        let enter_held = self.enter_down;

        // What the player sees before the frame.
        let was_focus = self.login.focused();
        let was_remember = self.login.remember;
        // As `App` has it: the Remember line appears once the store says it is there.
        self.vault.poll();
        let vault = self.vault.store().is_some();
        let mut vis = Vis {
            focus: if !vault && was_focus == Field::Remember {
                Field::Password
            } else {
                was_focus
            },
            selected: self.browser.selected,
            toggled: false,
            remember: was_remember,
        };

        // The model's frame, with and without the store filling the box first.
        self.m.follow();
        let seen = Seen {
            vault,
            zones: &self.zones,
            drawn: &self.drawn,
        };
        let mut plain = self.m.clone();
        let mut plain_vis = vis;
        plain.apply(&mut plain_vis, &seen, keys, click);
        let filled = self.m.may_fill(vault).map(|saved| {
            let mut m = self.m.clone();
            m.fill(&saved);
            // Filling ticks Remember.
            let mut v = Vis {
                remember: true,
                ..vis
            };
            m.apply(&mut v, &seen, keys, click);
            (m, v)
        });

        // The real frame.
        let spot = match click {
            Some(Click::Play) => Some(Spot::Play),
            Some(Click::Field(f)) => Some(Spot::Field(f)),
            Some(Click::Zone(row)) => Some(Spot::Zone(row)),
            Some(Click::Ship) => Some(Spot::Spectate),
            Some(Click::Sandbox) => Some(Spot::Sandbox),
            Some(Click::Nothing) | None => None,
        };
        let choice = form_frame(
            FormParts {
                login: &mut self.login,
                recall: &mut self.recall,
                browser: &mut self.browser,
                hold: &mut self.hold,
                guard: &mut self.guard,
            },
            &self.vault,
            FormInput {
                strokes: &strokes,
                shift: false,
                clicked: click.is_some(),
                pointed: spot,
                drawn_zones: &self.drawn,
                enter_held,
                now: self.now,
            },
        );
        if enter == Some(Ent::Tap) {
            self.enter_down = false;
        }

        // Which of the two the real frame was. An untouched password for a
        // name and zone the keys have just changed leaves at Play, or at the
        // start of the next frame: either is right for this one.
        let matches = |m: &Model| {
            let mut after = m.clone();
            after.follow();
            self.login.password == m.pw || self.login.password == after.pw
        };
        let ticked_by_itself = self.login.remember && !was_remember && !plain_vis.toggled;
        let was_filled;
        match filled {
            Some((m, v)) if matches(&m) && (!matches(&plain) || ticked_by_itself) => {
                self.m = m;
                vis = v;
                was_filled = true;
                self.stats.fills += 1;
            }
            _ if matches(&plain) => {
                self.m = plain;
                vis = plain_vis;
                was_filled = false;
            }
            other => {
                let also = other
                    .map(|(m, _)| format!(", or {:?} had the store filled it first", m.pw))
                    .unwrap_or_default();
                return viol(
                    "BOX",
                    format!(
                        "the password box holds {:?}; the keys pressed and the rules say {:?}{also} (name {:?}, zone {:?})",
                        self.login.password, plain.pw, self.login.name, self.login.server
                    ),
                );
            }
        }
        // The frame handed the store any check a refusal left, once the vault
        // had answered: recorded on the model the frame chose.
        self.handed_over();
        if self.login.password != self.m.pw {
            self.m.follow();
        }
        if self.login.name != self.m.name || self.login.server != self.m.server {
            return viol(
                "MODEL",
                format!(
                    "name/zone differ from the model: form {:?} {:?}, model {:?} {:?}",
                    self.login.name, self.login.server, self.m.name, self.m.server
                ),
            );
        }
        if self.login.remember && !was_remember && !vis.toggled && !was_filled {
            return viol(
                "TICK",
                "Remember became ticked with no click or Space on it and no saved password filled in",
            );
        }

        // A waiting Play gives way to the player's next key or click, and to
        // a change of name or zone.
        let since = self.now.duration_since(self.m.screen_since);
        let takes_back = click.is_some()
            || keys.iter().any(|k| match k {
                K::Ch(_) | K::ChRep(_) | K::Back(_) | K::Tab | K::Esc => true,
                K::Down(r) | K::Up(r) => !r,
            })
            || (enter_pressed && since >= ANSWER_WAIT);
        if takes_back {
            self.m.pending = None;
        }
        if self
            .m
            .pending
            .as_ref()
            .is_some_and(|p| p.acct != self.m.acct())
        {
            self.m.pending = None;
        }

        // Whether the player asked for a login in this frame.
        let asked = (enter_pressed || click == Some(Click::Play)) && since >= ANSWER_WAIT;
        if asked {
            self.stats.plays += 1;
        }
        let quit = matches!(choice, Some(Choice::Quit));
        let sandbox = matches!(choice, Some(Choice::Sandbox));
        match choice {
            Some(Choice::Connect(o)) => {
                self.stats.connects += 1;
                let waited = !asked;
                if waited {
                    match &self.m.pending {
                        Some(_) => {
                            if !matches!(self.m.kind, Kind::Saved { .. }) {
                                return viol(
                                    "I1",
                                    format!(
                                        "a Play that was waiting for the saved password went with \
                                         something else in the box ({:?})",
                                        self.m.kind
                                    ),
                                );
                            }
                            self.stats.held_plays_sent += 1;
                        }
                        None => {
                            return viol(
                                "I1",
                                format!(
                                    "a login was made {} ms after the screen appeared with no \
                                     Enter or click on Play for it (enter pressed: {enter_pressed}, \
                                     click: {click:?})",
                                    since.as_millis()
                                ),
                            );
                        }
                    }
                }
                // A Play is made from the form as it stands: an untouched
                // password for another name and zone has left by now.
                self.m.follow();
                self.check_sent(&o)?;
                self.m.pending = None;
                if self.command_line_form {
                    self.stats.command_line_plays += 1;
                }
                // As `App` has it: the form is kept as the last choice.
                self.login.save(&self.file);
                self.connect(*o, no_socket);
            }
            _ => {
                // L1: a click on Play with everything in place must send.
                let mut at_play = self.m.clone();
                at_play.follow();
                if click == Some(Click::Play)
                    && since >= ANSWER_WAIT
                    && at_play.sendable()
                    && !quit
                    && !sandbox
                {
                    return viol(
                        "L1",
                        format!(
                            "Play was clicked with a name, a zone and a password in the box, and \
                             nothing was sent; the form says {:?}",
                            self.login.error
                        ),
                    );
                }
                if asked && at_play.pw.is_empty() {
                    self.m.pending = Some(Pending {
                        acct: self.m.acct(),
                    });
                }
            }
        }
        self.m.framed_since_owed = true;
        if self.vault.store().is_some() {
            self.m.framed_with_store = true;
        }
        // The screen is drawn: the rows a later click will be measured against.
        self.drawn = (self.browser.zones.iter().enumerate())
            .map(|(i, z)| (i, z.address.clone()))
            .collect();
        self.absorb()?;
        if quit {
            // Esc on the form: the program ends, and is started again.
            self.kill(Start::Plain(VaultAt::Ready))?;
        } else if sandbox {
            // As `App` has it: the form is kept for the way back.
            self.scr = Scr::Game { straight: None };
        }
        Ok(())
    }

    /// I2 and I3, on what a Play is about to send.
    fn check_sent(&mut self, o: &ServerOptions) -> Result<(), Viol> {
        if o.password != self.m.pw {
            return viol(
                "I2",
                format!(
                    "the login carries {:?}, and the box, by the keys pressed and the rules, \
                     holds {:?} ({:?})",
                    o.password, self.m.pw, self.m.kind
                ),
            );
        }
        if o.password.is_empty() || o.password.starts_with('\0') {
            return viol("I2", "the login carries an empty or NUL-led password");
        }
        if o.password.chars().count() > BOX_MAX {
            return viol(
                "I2",
                "the login carries more than 31 characters of password",
            );
        }
        if o.name != self.m.name.trim() || o.server != self.m.server.trim() {
            return viol(
                "I2",
                format!(
                    "the login goes as {:?} to {:?}; the form shows {:?} and {:?}",
                    o.name, o.server, self.m.name, self.m.server
                ),
            );
        }
        let a = entry(&o.name, &o.server);
        if let Kind::Saved { acct, .. } | Kind::Returned { acct } = &self.m.kind
            && *acct != a
        {
            return viol(
                "I2",
                format!("a password put in the box for {acct} goes to {a}"),
            );
        }
        // Refusals are kept by name: a password refused as wrong at one zone
        // is not sent again unasked at any other.
        let k = key(&o.name).unwrap_or_default();
        if self.m.kind != Kind::Player
            && let Some(r) = self
                .m
                .refused
                .iter()
                .find(|r| r.acct == k && r.password == o.password)
        {
            return viol(
                format!(
                    "I3/{}{}",
                    if r.saved_untouched {
                        "saved-untouched"
                    } else {
                        "typed"
                    },
                    if r.redirected { "/redirected" } else { "" }
                ),
                format!(
                    "{:?} was refused as wrong for {k} and is sent again to {a} without the \
                     player typing it ({:?})",
                    o.password, self.m.kind
                ),
            );
        }
        // A password the player typed, sent where it was refused, is their own
        // new try: it may come back with the form and be sent again.
        if self.m.kind == Kind::Player {
            self.m.refused.retain(|r| r.acct != k);
        }
        Ok(())
    }

    /// The `Choice::Connect` arm of `App`'s frame.
    fn connect(&mut self, o: ServerOptions, no_socket: bool) {
        let a = entry(&o.name, &o.server);
        let net = if no_socket {
            Err("no socket".to_string())
        } else if let Some(wire) = self.wire.as_mut() {
            if wire.addresses().contains(&o.server) {
                // A new connection: the zones start it with nothing heard.
                wire.reset();
                self.stats.wire_logins += 1;
                // The automatic order offers OpenSec first and waits a second
                // and a half for these zones, which only speak VIE, before
                // falling back. One login in twelve goes that way; the rest
                // ask for VIE by name, which changes the handshake and not
                // the login.
                let supplied = Supplied::default();
                let mut direct = o.clone();
                if !self.stats.wire_logins.is_multiple_of(12)
                    && let Ok(vie) =
                        oss_session::security::SecurityMode::parse("vie", &supplied.mechanisms)
                {
                    direct.security = vie;
                }
                Online::connect(&direct, (800, 600), &supplied).map(Some)
            } else {
                // Never to an address this harness did not bind.
                Err("not a zone of this test".to_string())
            }
        } else {
            Ok(None)
        };
        match net {
            Ok(net) => {
                self.scr = Scr::Connecting(Box::new(Conn {
                    sent: Some(Sent {
                        key: key(&o.name),
                        opts: o,
                        acct: a,
                    }),
                    prompt: None,
                    prompt_seen: None,
                    guard: EnterGuard::default(),
                    created: false,
                    net,
                }));
            }
            Err(e) => {
                self.login.error = Some(e);
                self.login.came_back(false, true);
                if !self.m.pw.is_empty() && !matches!(self.m.kind, Kind::Saved { .. }) {
                    self.m.kind = Kind::Returned { acct: a };
                }
            }
        }
    }

    /// The form comes back: from the connecting screen, or through
    /// `back_to_front_end` from the game.
    fn back(&mut self, ended: LoginEnd, from_game: bool) -> Result<(), Viol> {
        if from_game {
            self.login.error = None;
        }
        // What the store holds for the account, read before the form comes
        // back: coming back may hand the store a delete, which its own thread
        // can run before the rules below look.
        let kept_before: Option<String> = self
            .m
            .key()
            .and_then(|a| self.store.st().kept.get(&a).cloned());
        self.recall = back_on_the_form(&mut self.login, ended, &self.vault);
        self.hold = None;
        self.command_line_form = false;
        self.guard = EnterGuard::new(self.now, self.enter_down);
        self.drawn.clear();
        if from_game {
            // `self.input.clear()`
            self.enter_down = false;
        }
        self.scr = Scr::Form;

        let a = self.m.acct();
        let k = self.m.key();
        if ended.refused == Some(WRONG) {
            self.stats.refused_wrong += 1;
            if let (Some(place), Some(a)) = (&a, &k) {
                self.m.closed.insert(a.clone());
                // The saved password, untouched: whole, or cut to what a
                // login carries.
                let saved_untouched =
                    matches!(&self.m.kind, Kind::Saved { acct, .. } if acct == place);
                self.m.refused.insert(Refusal {
                    acct: a.clone(),
                    password: self.m.pw.clone(),
                    redirected: ended.redirected,
                    saved_untouched,
                });
                // What the store holds for the account, as much of it as a
                // login carries, is what was refused -- now, or once a save
                // still on its way has been made.
                let same = |s: &String| s.chars().take(BOX_MAX).eq(self.m.pw.chars());
                let refused_is_saved = !self.m.pw.is_empty()
                    && (kept_before.as_ref().is_some_and(same)
                        || self.m.expect_save.iter().any(|(w, s)| w == a && same(s)));
                if !ended.redirected {
                    if saved_untouched && self.m.unconfirmed_save.as_ref() != Some(a) {
                        self.m.owed_forgets.push(a.clone());
                        self.m.framed_since_owed = false;
                    } else {
                        // Anything else refused -- typed, or a save still on
                        // its way -- the form asks the store to check against
                        // the saved one, handed over as the form comes back
                        // once the vault has answered.
                        if !self.m.pw.is_empty() {
                            // A check still waiting for the store to be
                            // known, for another name or another password,
                            // is never made: the form keeps it owed.
                            if let Some(old) = self
                                .m
                                .check_pending
                                .take_if(|c| c.name != *a || c.password != self.m.pw)
                            {
                                self.m.delete_owed.insert(old.name);
                            }
                            self.m.check_pending = Some(Check {
                                name: a.clone(),
                                password: self.m.pw.clone(),
                                failed: false,
                                read: false,
                                own: false,
                                or_delete: saved_untouched || refused_is_saved,
                            });
                        }
                        if saved_untouched || refused_is_saved {
                            // Deleted if the store holds what was refused
                            // when it gets to it: a save still on its way, or
                            // a typed password equal to the saved one.
                            self.m.allowed_forgets.push(a.clone());
                        }
                    }
                }
            }
            self.m.pw.clear();
            self.m.kind = Kind::Fresh;
            // `back_on_the_form` hands the check over as the form comes back.
            self.handed_over();
        } else {
            if ended.refused.is_some() {
                self.stats.refused_other += 1;
            }
            if !self.m.pw.is_empty()
                && !matches!(self.m.kind, Kind::Saved { .. })
                && let Some(a) = &a
            {
                self.m.kind = Kind::Returned { acct: a.clone() };
            }
        }
        self.m.answers.clear();
        self.m.pending = None;
        self.m.screen_since = self.now;
        if self.login.password != self.m.pw {
            return viol(
                "BOX",
                format!(
                    "the form came back with {:?} in the box; the rules say {:?}",
                    self.login.password, self.m.pw
                ),
            );
        }
        self.absorb()
    }

    // -- the connecting screen -------------------------------------------------

    /// One frame of the connecting screen: the question
    /// over it, or Esc.
    fn connecting_frame(&mut self, keys: &[K], enter: Option<Ent>) -> Result<(), Viol> {
        let mut strokes: Vec<Stroke> = keys.iter().map(|k| stroke(*k)).collect();
        let mut enter_pressed = false;
        match enter {
            Some(Ent::Tap | Ent::Hold) if !self.enter_down => {
                strokes.push(Stroke::press(KeyCode::Enter).typing('\r'));
                self.enter_down = true;
                enter_pressed = true;
            }
            Some(_) => strokes.push(Stroke::press(KeyCode::Enter).typing('\r').repeated(true)),
            None => {}
        }
        let now = self.now;
        let enter_held = self.enter_down;
        let Scr::Connecting(conn) = &mut self.scr else {
            return Ok(());
        };
        let strokes = conn.guard.filter(&strokes, enter_held, now);
        let mut give_up = None;
        let mut create = false;
        if let Some(prompt) = conn.prompt.as_mut() {
            let first = conn.prompt_seen.is_none();
            let seen = *conn.prompt_seen.get_or_insert(now);
            match prompt.input(&strokes, false, now) {
                Some(Answer::Create) => {
                    let said_yes = enter_pressed
                        || keys
                            .iter()
                            .any(|k| matches!(k, K::Ch(c) if c.eq_ignore_ascii_case(&'y')));
                    if first || now.duration_since(seen) < ANSWER_WAIT || !said_yes {
                        return viol(
                            "I1/create",
                            format!(
                                "the name was created {} ms after the question appeared, yes \
                                 pressed: {said_yes}",
                                now.duration_since(seen).as_millis()
                            ),
                        );
                    }
                    create = true;
                }
                Some(Answer::Cancel) => give_up = Some("No account was created.".to_string()),
                Some(Answer::Disconnect) => {
                    give_up = Some("Disconnected from the zone.".to_string());
                }
                Some(Answer::Send(_)) | None => {}
            }
        } else if strokes
            .iter()
            .any(|s| s.first_press() == Some(KeyCode::Escape))
        {
            give_up = Some("Cancelled".to_string());
        }
        if enter == Some(Ent::Tap) {
            self.enter_down = false;
        }
        if create {
            conn.prompt = None;
            conn.created = true;
            self.stats.new_names_made += 1;
            if let Some(net) = conn.net.as_mut() {
                net.create_account();
            }
            return Ok(());
        }
        if let Some(why) = give_up {
            return self.leave_connecting(Some(why), None);
        }
        Ok(())
    }

    /// Back to the form from the connecting screen, or out of the program
    /// when there was no form.
    fn leave_connecting(
        &mut self,
        give_up: Option<String>,
        failed: Option<(String, LoginEnd)>,
    ) -> Result<(), Viol> {
        let Scr::Connecting(conn) = std::mem::replace(&mut self.scr, Scr::Form) else {
            return Ok(());
        };
        let mut conn = *conn;
        let (error, mut ended) = match failed {
            Some((e, ended)) => (Some(e), ended),
            None => (None, LoginEnd::default()),
        };
        if let Some(net) = conn.net.as_mut() {
            if error.is_none() {
                net.disconnect();
            }
            ended = net.login_end();
        }
        match conn.sent {
            Some(_) => {
                self.login.error = error.or(give_up);
                self.back(ended, false)
            }
            None => self.kill(Start::Plain(VaultAt::Ready)),
        }
    }

    /// The zone answers the login.
    fn zone(&mut self, ev: ZoneEv) -> Result<(), Viol> {
        let Scr::Connecting(conn) = &mut self.scr else {
            return Ok(());
        };
        if conn.prompt.is_some() {
            return Ok(());
        }
        // Over the wire, the zone is told what to answer and the real
        // connection is pumped until it has heard it.
        let ev = if let Some(net) = conn.net.as_mut() {
            let Some(sent) = conn.sent.clone() else {
                return Ok(());
            };
            let wire = self.wire.as_mut().expect("a wire world");
            let created = conn.created;
            match wire.answer(net, &sent, ev, created)? {
                Some(ev) => ev,
                None => return Ok(()),
            }
        } else {
            ev
        };
        let Scr::Connecting(conn) = &mut self.scr else {
            return Ok(());
        };
        match ev {
            ZoneEv::OfferNew if !conn.created => {
                // As the connecting screen does.
                conn.prompt = Some(Prompt::new_account(None, None));
                conn.prompt_seen = None;
                conn.guard = EnterGuard::new(self.now, self.enter_down);
                Ok(())
            }
            // A second "unknown name" is a refusal, not a loop.
            ZoneEv::OfferNew => self.leave_connecting(
                None,
                Some((
                    "refused".into(),
                    LoginEnd {
                        refused: Some(oss_proto::s2c::login_code::NEW_USER),
                        redirected: false,
                    },
                )),
            ),
            ZoneEv::Refuse { code, redirected } => self.leave_connecting(
                None,
                Some((
                    "The zone refused the login".into(),
                    LoginEnd {
                        refused: Some(code),
                        redirected,
                    },
                )),
            ),
            ZoneEv::Timeout => {
                self.leave_connecting(None, Some(("timed out".into(), LoginEnd::default())))
            }
            ZoneEv::Accept { code, caret, .. } => {
                let Scr::Connecting(conn) = std::mem::replace(&mut self.scr, Scr::Form) else {
                    return Ok(());
                };
                self.stats.accepted += 1;
                let Some(sent) = conn.sent else {
                    self.scr = Scr::Game { straight: None };
                    return Ok(());
                };
                // As `App` does when the zone lets the login in.
                let shown = if caret {
                    format!("^{}", sent.opts.name)
                } else {
                    sent.opts.name.clone()
                };
                let store = self.vault.store();
                let vault = store.is_some();
                let checked = code != NO_SCORES && !caret;
                let ticked = self.login.remember;
                entered(&mut self.login, store.as_ref(), Some(code), Some(&shown));
                let k = sent.key.clone().unwrap_or_default();
                self.m.closed.remove(&k);
                if checked {
                    self.m
                        .refused
                        .retain(|r| !(r.acct == k && r.password == sent.opts.password));
                }
                if vault && checked && ticked && sent.key.is_some() {
                    self.m
                        .expect_save
                        .push_back((k.clone(), sent.opts.password.clone()));
                    self.m.kind = Kind::Saved {
                        acct: sent.acct.clone(),
                        exact: true,
                    };
                    self.m.unconfirmed_save = Some(k.clone());
                    self.m.reopen_on_save = Some(k);
                }
                self.scr = Scr::Game { straight: None };
                self.absorb()
            }
        }
    }

    /// Leaving the game: `back_to_front_end`.
    fn leave_game(&mut self, refused: Option<u8>) -> Result<(), Viol> {
        let Scr::Game { straight } = self.scr else {
            return Ok(());
        };
        let ended = LoginEnd {
            refused,
            redirected: refused.is_some(),
        };
        if let Some((zone, name)) = straight {
            // No form was passed through: one is made from the file and what
            // the run was playing.
            let mut z = base_options();
            z.server = self.zones[zone % self.zones.len()].clone();
            z.name = name.into();
            z.password = "CmdLine7".into();
            self.login = Login::load(Some(&self.file), None, Box::new(z));
            self.sync_model_to_form();
            // Given on the command line for this run: the player's own try.
            if let Some(a) = self.m.key() {
                self.m.refused.retain(|r| r.acct != a);
            }
        }
        self.back(ended, true)
    }

    /// The window is closed and the program started again, with the same store.
    fn kill(&mut self, start: Start) -> Result<(), Viol> {
        self.stats.restarts += 1;
        if let Scr::Connecting(conn) = &mut self.scr
            && let Some(net) = conn.net.as_mut()
        {
            net.disconnect();
        }
        // At exit a store still being asked for has two seconds to answer,
        // and a delete still waiting for it on the form is handed over: here
        // it answers, the kindest reading of that wait.
        if let Some(tx) = self.vault_answer.take() {
            let _ = tx.send(Some(self.dyn_store()));
        }
        // A store found only now, at exit, adopts nothing: as `App` has it,
        // the wait takes the answer without the adopting a store found while
        // running starts with, which the next start does instead. A listing
        // now is a refusal's, not the adopting's.
        if matches!(self.vault, Vault::Asking(..)) {
            self.m.adopt_next = false;
        }
        self.vault.wait(Duration::from_secs(2));
        hand_deletes_to_the_store(&mut self.login, None, &self.vault);
        self.handed_over();
        // `remember::finish_pending` at exit: here every job asked for is
        // let finish, which is the kindest reading of a two-second wait.
        self.store.set_gate(false);
        self.absorb()?;
        if let Some(w) = self.m.owed_forgets.first() {
            return viol(
                "I4/quit",
                format!(
                    "the saved password for {w} was refused as wrong and the program closed \
                     before it was deleted: it is still in the store for the next start"
                ),
            );
        }
        self.m.expect_save.clear();
        self.start(start);
        Ok(())
    }

    /// The window is closed with the password store not answering until the
    /// program has ended: a store still being asked for never says, a call
    /// already waiting comes back with nothing done, and every job not yet
    /// begun is never run. Each refusal whose check, or delete, the store
    /// never began was noted as owed when it was asked for, and the next start
    /// must treat it as owed.
    fn hang(&mut self, start: Start) -> Result<(), Viol> {
        self.stats.restarts += 1;
        self.stats.hangs += 1;
        if let Scr::Connecting(conn) = &mut self.scr
            && let Some(net) = conn.net.as_mut()
        {
            net.disconnect();
        }
        if matches!(self.vault, Vault::Asking(..)) {
            self.m.adopt_next = false;
        }
        // No answer: the wait ends with no store.
        self.vault_answer = None;
        self.vault.wait(Duration::from_secs(2));
        hand_deletes_to_the_store(&mut self.login, None, &self.vault);
        self.handed_over();
        remember::abandon_pending();
        self.store.die();
        self.m.hanging = true;
        let absorbed = self.absorb();
        self.m.hanging = false;
        absorbed?;
        for w in std::mem::take(&mut self.m.owed_forgets) {
            self.m.delete_owed.insert(w);
        }
        for w in std::mem::take(&mut self.m.allowed_forgets) {
            self.m.may_retry_next.insert(w);
        }
        self.m.expect_save.clear();
        self.m.adopt_saves.clear();
        self.m.older_goes.clear();
        self.m.older_may_go.clear();
        self.store = self.store.reborn();
        self.m.log_seen = 0;
        self.start(start);
        Ok(())
    }

    fn step(&mut self, ev: &Ev) -> Result<(), Viol> {
        self.stats.steps += 1;
        match ev {
            Ev::Frame {
                dt,
                keys,
                enter,
                click,
                no_socket,
            } => {
                self.now += Duration::from_millis(u64::from(*dt));
                match self.scr {
                    Scr::Form => self.form_frame(keys, *enter, *click, *no_socket),
                    Scr::Connecting(_) => self.connecting_frame(keys, *enter),
                    Scr::Game { .. } => {
                        match enter {
                            Some(Ent::Hold) => self.enter_down = true,
                            Some(Ent::Tap) => self.enter_down = false,
                            _ => {}
                        }
                        Ok(())
                    }
                }
            }
            Ev::EnterUp => {
                self.enter_down = false;
                Ok(())
            }
            Ev::Wheel(rows) => {
                if self.on_form() && !self.zones.is_empty() {
                    // As the window's mouse-wheel handler does.
                    let was = self.browser.selected;
                    self.browser.scroll_by(*rows);
                    self.login.focus_zones();
                    if let Some(z) = self.browser.zones.get(self.browser.selected) {
                        self.login.server.clone_from(&z.address);
                        self.login.error = None;
                    }
                    // The model: the row lit moves, and the Zone field follows.
                    let last = self.zones.len() as i64 - 1;
                    let at = (was as i64 + i64::from(*rows)).clamp(0, last) as usize;
                    self.m.server.clone_from(&self.zones[at]);
                }
                Ok(())
            }
            Ev::StoreGate(shut) => {
                self.store.set_gate(*shut);
                self.absorb()
            }
            Ev::StoreRelease => {
                self.store.release_one();
                self.absorb()
            }
            Ev::StoreFail(bits) => {
                let mut st = self.store.st();
                st.fail_load = bits & 1 != 0;
                st.fail_save = bits & 2 != 0;
                st.fail_forget = bits & 4 != 0;
                Ok(())
            }
            Ev::VaultAnswer(yes) => {
                if let Some(tx) = self.vault_answer.take() {
                    let _ = tx.send(yes.then(|| self.dyn_store()));
                    // Found, the store adopts older entries first.
                    self.m.adopt_next |= *yes;
                }
                Ok(())
            }
            Ev::Resort => {
                self.browser.zones.reverse();
                self.zones.reverse();
                Ok(())
            }
            Ev::Zone(z) => self.zone(*z),
            Ev::LeaveGame(refused) => self.leave_game(*refused),
            Ev::Kill(start) => self.kill(*start),
            Ev::Hang(start) => self.hang(*start),
        }
    }
}

// ---------------------------------------------------------------------------
// The generator.
// ---------------------------------------------------------------------------

const NAMES: [&str; 4] = ["a", "ab", "b", "A"];
const NAME_KEYS: [char; 5] = ['a', 'b', 'A', ' ', ':'];
/// `@` makes a zone whose name and zone cannot be read back by its last `@`.
const ZONE_KEYS: [char; 5] = ['1', ':', 'z', ' ', '@'];
/// `ő` has no Windows-1252 byte; `é` and `€` have one.
const PASSWORD_KEYS: [char; 9] = [
    'p', 'q', '*', ' ', '1', '\u{e9}', '\u{20ac}', '\u{151}', 'S',
];
const GAPS: [u32; 22] = [
    1, 1, 16, 16, 16, 16, 16, 100, 399, 400, 401, 499, 500, 501, 749, 750, 751, 1000, 7999, 8000,
    8001, 3000,
];
const REFUSALS: [u8; 9] = [0x02, 0x02, 0x02, 0x02, 0x0E, 0x04, 0x03, 0x0B, 0x13];

fn gen_setup(rng: &mut Rng, zones: &[String], wire: bool) -> Setup {
    let mut kept = Vec::new();
    for name in ["a", "ab", "b"] {
        {
            if !rng.chance(70) {
                continue;
            }
            let i = kept.len();
            let saved = match rng.below(if wire { 14 } else { 18 }) {
                0 => "p".to_string(),
                1 => "pq".to_string(),
                2 => "x".repeat(31),
                3 => "x".repeat(32),
                4 => "x".repeat(40),
                5 => " leading".to_string(),
                6 => "trail ".to_string(),
                7 => "caf\u{e9}\u{20ac}".to_string(),
                8 => "*".to_string(),
                14 => String::new(),
                15 => "\0nul".to_string(),
                16 => "no\u{151}byte".to_string(),
                17 => "mid\0nul".to_string(),
                _ => format!("Saved{i}"),
            };
            kept.push((name.to_string(), saved));
        }
    }
    let vault = match rng.below(10) {
        0 => VaultAt::None,
        1 | 2 => VaultAt::Asking,
        _ => VaultAt::Ready,
    };
    let start = if wire {
        Start::Plain(VaultAt::Ready)
    } else {
        match rng.below(10) {
            0 => Start::CommandLine(vault, rng.below(3), rng.pick(&NAMES)),
            1 => Start::Straight(rng.below(3), rng.pick(&NAMES)),
            _ => Start::Plain(vault),
        }
    };
    let file = (wire || rng.chance(80)).then(|| {
        (
            zones[rng.below(zones.len())].clone(),
            rng.pick(&NAMES).to_string(),
        )
    });
    // More often than not the name and zone the form opens on have a saved
    // password, as a returning player's do.
    if let Some((_, name)) = &file
        && rng.chance(60)
        && let Some(k) = key(name)
        && !kept.iter().any(|(who, _)| *who == k)
    {
        kept.push((k, format!("Saved{}", kept.len())));
    }
    // Now and then, entries an older version kept for a name in each zone:
    // all one password, or not, beside the name's own entry or not.
    for name in ["a", "ab", "b"] {
        if !rng.chance(25) {
            continue;
        }
        let first = rng.below(zones.len());
        let count = 1 + rng.below(zones.len().min(3));
        let agree = rng.chance(60);
        let shared = if rng.chance(50) {
            kept.iter()
                .find(|(who, _)| who == name)
                .map_or_else(|| format!("Older{}", kept.len()), |(_, p)| p.clone())
        } else {
            format!("Older{}", kept.len())
        };
        for j in 0..count {
            let zone = &zones[(first + j) % zones.len()];
            let password = if agree || j == 0 {
                shared.clone()
            } else {
                format!("Older{}", kept.len())
            };
            kept.push((format!("{name}@{zone}"), password));
        }
    }
    Setup {
        kept,
        start,
        file,
        zones: zones.to_vec(),
    }
}

fn gen_start(rng: &mut Rng, wire: bool) -> Start {
    if wire {
        return Start::Plain(VaultAt::Ready);
    }
    let vault = match rng.below(10) {
        0 => VaultAt::None,
        1 | 2 => VaultAt::Asking,
        _ => VaultAt::Ready,
    };
    match rng.below(10) {
        0 => Start::CommandLine(vault, rng.below(3), rng.pick(&NAMES)),
        1 => Start::Straight(rng.below(3), rng.pick(&NAMES)),
        _ => Start::Plain(vault),
    }
}

fn gen_frame(rng: &mut Rng, w: &World, wire: bool) -> Ev {
    let dt = rng.pick(&GAPS);
    let mut click = None;
    if rng.chance(28) {
        click = Some(match rng.below(100) {
            0..=34 => Click::Play,
            35..=44 => Click::Field(Field::Name),
            45..=62 => Click::Field(Field::Password),
            63..=70 => Click::Field(Field::Remember),
            71..=75 => Click::Field(if wire { Field::Password } else { Field::Server }),
            76..=92 => Click::Zone(rng.below(3)),
            93..=95 => Click::Nothing,
            96..=97 => Click::Ship,
            _ => Click::Sandbox,
        });
    }
    let focus = match click {
        Some(Click::Field(f)) => f,
        Some(Click::Zone(_)) => Field::Zones,
        Some(Click::Ship) => Field::Ship,
        _ => w.login.focused(),
    };
    let mut keys = Vec::new();
    let mut enter = None;
    if click == Some(Click::Sandbox) {
        // nothing more
    } else if focus == Field::Zones {
        for _ in 0..rng.below(3) {
            let repeat = rng.chance(25);
            keys.push(if rng.chance(60) {
                K::Down(repeat)
            } else {
                K::Up(repeat)
            });
        }
        // Tab away, alone, so the list is left as well as walked.
        if keys.is_empty() && rng.chance(25) {
            keys.push(K::Tab);
        }
    } else {
        let alphabet: &[char] = match focus {
            Field::Name => &NAME_KEYS,
            Field::Server => &ZONE_KEYS,
            _ => &PASSWORD_KEYS,
        };
        match rng.below(100) {
            // A long run of one key: to the box's limit and past it.
            0..=2 => {
                let c = rng.pick(alphabet);
                let n = rng.pick(&[30usize, 31, 32, 40]);
                keys.extend(std::iter::repeat_n(K::Ch(c), n));
            }
            // Backspace held down.
            3..=5 => {
                keys.push(K::Back(false));
                keys.extend(std::iter::repeat_n(K::Back(true), rng.below(40)));
            }
            _ => {
                for _ in 0..rng.below(4) {
                    keys.push(match rng.below(100) {
                        0..=4 => K::ChRep(rng.pick(alphabet)),
                        5..=59 => K::Ch(rng.pick(alphabet)),
                        60..=79 => K::Back(rng.chance(20)),
                        80..=94 => K::Tab,
                        _ => K::Ch(' '),
                    });
                }
            }
        }
        if click.is_none() && rng.chance(1) {
            keys.push(K::Esc);
        }
    }
    if keys.last() != Some(&K::Esc) && click != Some(Click::Sandbox) && rng.chance(30) {
        enter = Some(match rng.below(10) {
            0..=6 => Ent::Tap,
            7..=8 => Ent::Hold,
            _ => Ent::Repeat,
        });
    }
    Ev::Frame {
        dt,
        keys,
        enter,
        click,
        no_socket: !wire && rng.chance(4),
    }
}

/// The window is closed and the program started again: with the store shut,
/// sometimes with it never answering before the program has ended.
fn gen_end(rng: &mut Rng, w: &World, wire: bool) -> Ev {
    let start = gen_start(rng, wire);
    if w.store.st().gated && rng.chance(40) {
        Ev::Hang(start)
    } else {
        Ev::Kill(start)
    }
}

fn gen_event(rng: &mut Rng, w: &World, wire: bool) -> Ev {
    match &w.scr {
        Scr::Form => {
            let waiting = w.store.waiting() > 0;
            let idle = |rng: &mut Rng| Ev::Frame {
                dt: rng.pick(&GAPS),
                keys: Vec::new(),
                enter: None,
                click: None,
                no_socket: false,
            };
            // A form that has only just appeared is often left alone for a
            // moment, which is when the store looks up and fills the box.
            // A Play is waiting for the store: the zone moves under it with
            // no key going down, the store answers, time passes.
            if w.m.pending.is_some() && rng.chance(45) {
                return match rng.below(6) {
                    0 => Ev::Wheel(if rng.chance(50) { 1 } else { -1 }),
                    1 if w.login.focused() == Field::Zones => Ev::Frame {
                        dt: rng.pick(&GAPS),
                        keys: vec![if rng.chance(50) {
                            K::Down(true)
                        } else {
                            K::Up(true)
                        }],
                        enter: rng.chance(30).then_some(Ent::Repeat),
                        click: None,
                        no_socket: false,
                    },
                    2 | 3 => Ev::StoreRelease,
                    _ => idle(rng),
                };
            }
            // A refusal has just come back: sometimes the window is closed on
            // the spot, before the form has drawn once.
            if !w.m.owed_forgets.is_empty() && !w.m.framed_since_owed && rng.chance(8) {
                return gen_end(rng, w, wire);
            }
            // A refusal's check is waiting for a store that does not answer:
            // sometimes it never does before the program ends.
            if (!w.m.checks_out.is_empty() || w.m.check_pending.is_some())
                && w.store.st().gated
                && rng.chance(6)
            {
                return Ev::Hang(gen_start(rng, wire));
            }
            let fresh = w.now.duration_since(w.m.screen_since) < Duration::from_millis(1500);
            if fresh && rng.chance(45) {
                return idle(rng);
            }
            // A saved password standing in the box draws the player to it:
            // clear it, type over it, play it.
            if matches!(w.m.kind, Kind::Saved { .. } | Kind::Returned { .. }) && rng.chance(25) {
                let mut keys = Vec::new();
                match rng.below(5) {
                    0 => keys.push(K::Back(false)),
                    1 => keys.push(K::Ch(rng.pick(&PASSWORD_KEYS))),
                    2 => {
                        keys.push(K::Back(false));
                        keys.push(K::Ch(rng.pick(&PASSWORD_KEYS)));
                    }
                    _ => {}
                }
                return Ev::Frame {
                    dt: rng.pick(&GAPS),
                    keys,
                    enter: rng.chance(40).then_some(Ent::Tap),
                    click: Some(if rng.chance(70) {
                        Click::Field(Field::Password)
                    } else {
                        Click::Play
                    }),
                    no_socket: false,
                };
            }
            // A box the player has emptied is left standing, to see whether
            // anything creeps back into it.
            if w.m.kind == Kind::Player && w.m.pw.is_empty() && rng.chance(35) {
                return if rng.chance(70) {
                    idle(rng)
                } else {
                    Ev::Frame {
                        dt: rng.pick(&GAPS),
                        keys: Vec::new(),
                        enter: rng.chance(60).then_some(Ent::Tap),
                        click: rng.chance(50).then_some(Click::Play),
                        no_socket: false,
                    }
                };
            }
            match rng.below(100) {
                0..=2 => Ev::EnterUp,
                3..=5 => Ev::StoreGate(rng.chance(65)),
                6..=11 => Ev::StoreRelease,
                12 => Ev::StoreFail(if rng.chance(40) {
                    0
                } else {
                    rng.below(8) as u8
                }),
                13..=15 => Ev::VaultAnswer(rng.chance(85)),
                16 if rng.chance(50) => Ev::Wheel(if rng.chance(50) { 1 } else { -1 }),
                16 => Ev::Resort,
                17 => gen_end(rng, w, wire),
                18..=30 => Ev::Frame {
                    dt: rng.pick(&GAPS),
                    keys: Vec::new(),
                    enter: None,
                    click: None,
                    no_socket: false,
                },
                31..=36 if waiting => Ev::StoreRelease,
                _ => gen_frame(rng, w, wire),
            }
        }
        Scr::Connecting(conn) => {
            if conn.prompt.is_some() {
                return match rng.below(100) {
                    0..=3 => gen_end(rng, w, wire),
                    4..=9 => Ev::EnterUp,
                    _ => Ev::Frame {
                        dt: rng.pick(&GAPS),
                        keys: match rng.below(10) {
                            0 => vec![K::ChRep('y')],
                            1..=2 => vec![K::Ch('y')],
                            3..=4 => vec![K::Ch('n')],
                            5 => vec![K::Esc],
                            6 => vec![K::Ch('p')],
                            _ => Vec::new(),
                        },
                        enter: rng.chance(30).then(|| {
                            *[Ent::Tap, Ent::Tap, Ent::Hold, Ent::Repeat]
                                .get(rng.below(4))
                                .expect("in range")
                        }),
                        click: None,
                        no_socket: false,
                    },
                };
            }
            match rng.below(100) {
                0..=1 => gen_end(rng, w, wire),
                2..=4 => Ev::EnterUp,
                5..=14 => Ev::Frame {
                    dt: rng.pick(&GAPS),
                    keys: if rng.chance(30) {
                        vec![K::Esc]
                    } else {
                        Vec::new()
                    },
                    enter: rng.chance(40).then_some(Ent::Repeat),
                    click: None,
                    no_socket: false,
                },
                15..=49 => Ev::Zone(ZoneEv::Refuse {
                    code: rng.pick(&REFUSALS),
                    redirected: !wire && rng.chance(15),
                }),
                50..=79 => Ev::Zone(ZoneEv::Accept {
                    code: if rng.chance(15) { NO_SCORES } else { 0 },
                    caret: !wire && rng.chance(10),
                    redirected: !wire && rng.chance(15),
                }),
                80..=92 => Ev::Zone(ZoneEv::OfferNew),
                _ => Ev::Zone(ZoneEv::Timeout),
            }
        }
        Scr::Game { .. } => match rng.below(100) {
            0..=2 => gen_end(rng, w, wire),
            3..=9 => Ev::Frame {
                dt: rng.pick(&GAPS),
                keys: Vec::new(),
                enter: rng.chance(50).then_some(Ent::Hold),
                click: None,
                no_socket: false,
            },
            10..=24 if !wire => Ev::LeaveGame(Some(if rng.chance(70) { WRONG } else { 0x0E })),
            _ => Ev::LeaveGame(None),
        },
    }
}

// ---------------------------------------------------------------------------
// Running, shrinking, reporting.
// ---------------------------------------------------------------------------

fn replay(setup: &Setup, events: &[Ev], wire: bool) -> Result<Stats, (usize, Viol)> {
    assert!(
        !wire,
        "a wire case is not replayed: its zones' addresses are its own"
    );
    let mut w = World::new(setup, None);
    for (i, ev) in events.iter().enumerate() {
        if let Err(v) = w.step(ev) {
            return Err((i, v));
        }
    }
    Ok(w.stats.clone())
}

fn fails_as(setup: &Setup, events: &[Ev], class: &str) -> bool {
    matches!(replay(setup, events, false), Err((_, v)) if v.class == class)
}

/// The shortest sequence this can find that still breaks the same rule:
/// whole runs of events are taken out, then single ones, then the parts of
/// each frame, until nothing more can go.
fn shrink(setup: &Setup, events: &[Ev], class: &str) -> (Setup, Vec<Ev>) {
    let mut setup = setup.clone();
    let mut evs = events.to_vec();
    loop {
        let before = (evs.clone(), setup.kept.len());
        let mut chunk = evs.len().div_ceil(2).max(1);
        loop {
            let mut i = 0;
            while i < evs.len() {
                let end = (i + chunk).min(evs.len());
                let mut trial = evs.clone();
                trial.drain(i..end);
                if fails_as(&setup, &trial, class) {
                    evs = trial;
                } else {
                    i += chunk;
                }
            }
            if chunk == 1 {
                break;
            }
            chunk = chunk.div_ceil(2);
        }
        // Each frame made plainer.
        for i in 0..evs.len() {
            let Ev::Frame {
                dt,
                keys,
                enter,
                click,
                no_socket,
            } = evs[i].clone()
            else {
                continue;
            };
            let mut best = (dt, keys, enter, click, no_socket);
            #[allow(clippy::type_complexity)]
            let mut tries: Vec<(u32, Vec<K>, Option<Ent>, Option<Click>, bool)> = Vec::new();
            for shorter in [1u32, 16, 400, 500, 750] {
                if shorter < best.0 {
                    tries.push((shorter, best.1.clone(), best.2, best.3, best.4));
                }
            }
            tries.push((best.0, best.1.clone(), None, best.3, best.4));
            tries.push((best.0, best.1.clone(), best.2, None, best.4));
            tries.push((best.0, best.1.clone(), best.2, best.3, false));
            if best.2 == Some(Ent::Hold) {
                tries.push((best.0, best.1.clone(), Some(Ent::Tap), best.3, best.4));
            }
            for t in tries {
                let mut trial = evs.clone();
                trial[i] = Ev::Frame {
                    dt: t.0,
                    keys: t.1.clone(),
                    enter: t.2,
                    click: t.3,
                    no_socket: t.4,
                };
                if fails_as(&setup, &trial, class) {
                    evs = trial;
                    best = t;
                }
            }
            let mut k = 0;
            while k < best.1.len() {
                let mut keys = best.1.clone();
                keys.remove(k);
                let mut trial = evs.clone();
                trial[i] = Ev::Frame {
                    dt: best.0,
                    keys: keys.clone(),
                    enter: best.2,
                    click: best.3,
                    no_socket: best.4,
                };
                if fails_as(&setup, &trial, class) {
                    evs = trial;
                    best.1 = keys;
                } else {
                    k += 1;
                }
            }
        }
        // The store emptier, the start plainer.
        let mut k = 0;
        while k < setup.kept.len() {
            let mut trial = setup.clone();
            trial.kept.remove(k);
            if fails_as(&trial, &evs, class) {
                setup = trial;
            } else {
                k += 1;
            }
        }
        for plainer in [Start::Plain(VaultAt::Ready), Start::Plain(VaultAt::Asking)] {
            if setup.start != plainer && setup.start != Start::Plain(VaultAt::Ready) {
                let mut trial = setup.clone();
                trial.start = plainer;
                if fails_as(&trial, &evs, class) {
                    setup = trial;
                }
            }
        }
        if before == (evs.clone(), setup.kept.len()) {
            return (setup, evs);
        }
    }
}

fn describe(setup: &Setup, events: &[Ev], v: &Viol, seed: u64) -> String {
    let mut out = format!("### {} (seed {seed})\n\n{}\n\n", v.class, v.msg);
    out.push_str(&format!("Start: {:?}\n", setup.start));
    match &setup.file {
        Some((z, n)) => out.push_str(&format!("login.ini: name {n:?}, zone {z:?}\n")),
        None => out.push_str("login.ini: none\n"),
    }
    out.push_str(&format!("Zone list: {:?}\n", setup.zones));
    if setup.kept.is_empty() {
        out.push_str("Store: empty\n");
    }
    for (who, saved) in &setup.kept {
        out.push_str(&format!("Store: {who} -> {saved:?}\n"));
    }
    for (i, ev) in events.iter().enumerate() {
        out.push_str(&format!("{:>3}. {ev}\n", i + 1));
    }
    out
}

/// Classes of counterexample known and passed over, so that the test says
/// something about everything else. **Take a class out of this list when it
/// is fixed or decided**, and the test then holds it. `OSS_ADV_STRICT=1`
/// passes over nothing.
///
/// * `I3/saved-untouched/redirected`: a saved password refused as wrong by a
///   server a redirect led to is kept by design -- only the zone picked can
///   say its saved password is wrong -- and is offered again after a restart.
const KNOWN: [&str; 1] = ["I3/saved-untouched/redirected"];

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn bulk_zones() -> Vec<String> {
    vec!["z:1".into(), "z:11".into(), "y:1".into()]
}

/// One case: up to `len` generated events, stopped at the first violation.
fn run_case(
    seed: u64,
    len: usize,
    wire: bool,
    zones: &[String],
) -> (Setup, Vec<Ev>, Stats, Option<Viol>) {
    let mut rng = Rng(seed);
    // Over the wire, the zones on the list are the ones this case binds.
    let bound = wire.then(|| Wire::bind(zones.len()).expect("three sockets on 127.0.0.1"));
    let zones = bound
        .as_ref()
        .map_or_else(|| zones.to_vec(), Wire::addresses);
    let setup = gen_setup(&mut rng, &zones, wire);
    let mut w = World::new(&setup, bound);
    let mut events = Vec::new();
    let mut found = None;
    for _ in 0..len {
        let ev = gen_event(&mut rng, &w, wire);
        events.push(ev.clone());
        if let Err(v) = w.step(&ev) {
            found = Some(v);
            break;
        }
    }
    (setup, events, w.stats.clone(), found)
}

/// The campaign: random cases until the step budget is spent. Every class of
/// violation found is shrunk and reported once; the test fails if any was.
#[test]
fn login_adversarial_model() {
    let budget = env_u64("OSS_ADV_STEPS", 30_000);
    let first_seed = env_u64("OSS_ADV_SEED", 20_261_205);
    let case_len = env_u64("OSS_ADV_CASE", 250) as usize;
    let mut skip: BTreeSet<String> = std::env::var("OSS_ADV_SKIP")
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if std::env::var_os("OSS_ADV_STRICT").is_none() {
        skip.extend(KNOWN.iter().map(|k| k.to_string()));
    }
    let zones = bulk_zones();
    let mut total = Stats::default();
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    let mut skipped: BTreeMap<String, u64> = BTreeMap::new();
    let mut cases = 0u64;
    let mut seed = first_seed;
    while total.steps < budget {
        seed = seed.wrapping_add(1);
        cases += 1;
        let (setup, events, stats, v) = run_case(seed, case_len, false, &zones);
        total.add(&stats);
        let Some(v) = v else { continue };
        if skip.contains(&v.class) {
            *skipped.entry(v.class).or_default() += 1;
            continue;
        }
        if found.contains_key(&v.class) {
            *skipped.entry(v.class).or_default() += 1;
            continue;
        }
        assert!(
            fails_as(&setup, &events, &v.class),
            "seed {seed}: {} did not reproduce on replay -- the harness is not deterministic",
            v.class
        );
        let (small_setup, small) = shrink(&setup, &events, &v.class);
        let last = match replay(&small_setup, &small, false) {
            Err((_, last)) => last,
            Ok(_) => v.clone(),
        };
        let text = describe(&small_setup, &small, &last, seed);
        eprintln!("\nCOUNTEREXAMPLE\n{text}");
        found.insert(v.class, text);
    }
    eprintln!(
        "\nlogin_adversarial_model: {cases} cases from seed {first_seed:#x}, {total:?}\n\
         passed over (already reported or OSS_ADV_SKIP): {skipped:?}"
    );
    if let Ok(path) = std::env::var("OSS_ADV_OUT") {
        let mut text = format!(
            "cases {cases}, first seed {first_seed:#x}, {total:?}\npassed over: {skipped:?}\n\n"
        );
        for t in found.values() {
            text.push_str(t);
            text.push('\n');
        }
        let _ = std::fs::write(path, text);
    }
    assert!(
        found.is_empty(),
        "{} class(es) of counterexample: {:?}",
        found.len(),
        found.keys().collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// The wire: real connections to zones bound here, counted at the zone.
// ---------------------------------------------------------------------------

/// A login as a zone received it.
#[derive(Clone, Debug)]
struct Heard {
    name: Vec<u8>,
    password: Vec<u8>,
    new_user: bool,
}

/// A zone that answers a login with whatever it is told to, and keeps every
/// login it hears, byte for byte.
struct ScriptZone {
    socket: std::net::UdpSocket,
    net: oss_net::Server<std::net::SocketAddr>,
    start: Instant,
    heard: Vec<Heard>,
    /// Logins not yet answered.
    unanswered: VecDeque<std::net::SocketAddr>,
}

impl ScriptZone {
    fn bind() -> Option<Self> {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
        socket.set_nonblocking(true).ok()?;
        let mut net = oss_net::Server::new(oss_net::Config::server());
        net.add_acceptor(Box::new(oss_net::VieAcceptor::default()));
        Some(Self {
            socket,
            net,
            start: Instant::now(),
            heard: Vec::new(),
            unanswered: VecDeque::new(),
        })
    }

    fn address(&self) -> String {
        self.socket
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_default()
    }

    fn pump(&mut self) {
        let mut buf = vec![0u8; 2048];
        loop {
            match self.socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let now = self.start.elapsed().as_millis() as u64;
                    self.net.handle_datagram(now, from, &buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        let now = self.start.elapsed().as_millis() as u64;
        self.net.tick(now);
        while let Some((from, ev)) = self.net.poll_event() {
            if let oss_net::Event::Packet(p) = ev
                && let Ok(oss_proto::C2SPacket::Login(l)) = oss_proto::C2SPacket::decode(&p)
            {
                self.heard.push(Heard {
                    name: l.name.0.to_vec(),
                    password: l.password.0.to_vec(),
                    new_user: l.flags & 1 != 0,
                });
                self.unanswered.push_back(from);
            }
        }
        self.flush();
    }

    fn flush(&mut self) {
        while let Some((to, d)) = self.net.poll_transmit() {
            let _ = self.socket.send_to(&d, to);
        }
    }

    /// Answers the oldest unanswered login with `code`.
    fn answer(&mut self, code: u8) -> bool {
        use oss_proto::Packet;
        let Some(to) = self.unanswered.pop_front() else {
            return false;
        };
        let mut out = Vec::new();
        oss_proto::s2c::LoginResponse {
            code,
            server_version: 134,
            ..Default::default()
        }
        .encode(&mut out);
        self.net.send(&to, &out, true);
        self.flush();
        true
    }
}

struct Wire {
    zones: Vec<ScriptZone>,
}

/// A fixed-width field up to its first NUL.
fn to_nul(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    &bytes[..end]
}

impl Wire {
    fn bind(count: usize) -> Option<Self> {
        let zones: Option<Vec<ScriptZone>> = (0..count).map(|_| ScriptZone::bind()).collect();
        Some(Self { zones: zones? })
    }

    fn addresses(&self) -> Vec<String> {
        self.zones.iter().map(ScriptZone::address).collect()
    }

    fn reset(&mut self) {
        for z in &mut self.zones {
            z.pump();
            z.heard.clear();
            z.unanswered.clear();
        }
    }

    fn total_heard(&self) -> usize {
        self.zones.iter().map(|z| z.heard.len()).sum()
    }

    /// Pumps the connection and every zone until `done`, or five seconds.
    fn pump_until(&mut self, net: &mut Online, done: impl Fn(&Online, &Wire) -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            for z in &mut self.zones {
                z.pump();
            }
            net.pump();
            if done(net, self) {
                return true;
            }
            std::thread::sleep(Duration::from_micros(300));
        }
        false
    }

    /// The zone the login went to hears it, is held to I2 and I7, and answers
    /// as `ev` says. Says what the real connection then made of it.
    fn answer(
        &mut self,
        net: &mut Online,
        sent: &Sent,
        ev: ZoneEv,
        created: bool,
    ) -> Result<Option<ZoneEv>, Viol> {
        let Some(at) = self.addresses().iter().position(|a| *a == sent.opts.server) else {
            return viol(
                "I2/wire",
                format!(
                    "a login went to {:?}, which is no zone on the list",
                    sent.opts.server
                ),
            );
        };
        let want = 1 + usize::from(created);
        if !self.pump_until(net, |_, w| w.zones[at].heard.len() >= want) {
            return viol(
                "WIRE",
                format!(
                    "the zone heard {} login(s) on this connection in five seconds, not {want}: {:?}",
                    self.zones[at].heard.len(),
                    net.error
                ),
            );
        }
        // A moment more, for anything that should not have come.
        for _ in 0..3 {
            for z in &mut self.zones {
                z.pump();
            }
            net.pump();
        }
        if self.total_heard() != want {
            return viol(
                "I7",
                format!(
                    "one Play, and the zones heard {} logins (expected {want})",
                    self.total_heard()
                ),
            );
        }
        let password = oss_session::windows_1252::encode(&sent.opts.password).unwrap_or_default();
        let name = oss_session::windows_1252::encode(&sent.opts.name).unwrap_or_default();
        for (i, heard) in self.zones[at].heard.iter().enumerate() {
            if to_nul(&heard.password) != password.as_slice()
                || heard.password.len() != 32
                || password.is_empty()
                || password.len() > 31
            {
                return viol(
                    "I2/wire",
                    format!(
                        "the box held {:?}; the zone received the bytes {:?}",
                        sent.opts.password,
                        to_nul(&heard.password)
                    ),
                );
            }
            if to_nul(&heard.name) != name.as_slice() {
                return viol(
                    "I2/wire",
                    format!(
                        "the form named {:?}; the zone received {:?}",
                        sent.opts.name,
                        to_nul(&heard.name)
                    ),
                );
            }
            if heard.new_user != (i == 1) {
                return viol(
                    "I1/create",
                    format!(
                        "login {i} on the connection asked for a new name: {}",
                        heard.new_user
                    ),
                );
            }
        }
        let code = match ev {
            ZoneEv::Refuse { code, .. } => code,
            ZoneEv::Accept { code, .. } => code,
            ZoneEv::OfferNew => oss_proto::s2c::login_code::NEW_USER,
            // A real timeout takes too long to wait out: the zone stays silent
            // and the harness ends the connection as a timeout would.
            ZoneEv::Timeout => return Ok(Some(ZoneEv::Timeout)),
        };
        self.zones[at].answer(code);
        let heard = self.pump_until(net, |n, _| {
            n.error.is_some() || n.new_account.is_some() || n.session.admitted_with().is_some()
        });
        if !heard {
            return viol(
                "WIRE",
                format!("the client never heard the zone's {code:#04x}"),
            );
        }
        let made = if net.new_account.is_some() {
            ZoneEv::OfferNew
        } else if let Some(code) = net.session.admitted_with() {
            ZoneEv::Accept {
                code,
                caret: false,
                redirected: false,
            }
        } else {
            let end = net.login_end();
            match end.refused {
                Some(code) => ZoneEv::Refuse {
                    code,
                    redirected: end.redirected,
                },
                None => ZoneEv::Timeout,
            }
        };
        // The zones start the next Play with nothing heard.
        if !matches!(made, ZoneEv::OfferNew) {
            for z in &mut self.zones {
                z.heard.clear();
                z.unanswered.clear();
            }
        }
        Ok(Some(made))
    }
}

/// The same generator and the same model, with every login made over a real
/// connection to a zone bound here: what the zone received is compared byte
/// for byte with what was in the box, and counted.
#[test]
fn login_adversarial_wire() {
    let budget = env_u64("OSS_ADV_WIRE_STEPS", 4_000);
    let first_seed = env_u64("OSS_ADV_SEED", 20_261_205) ^ 0x5157;
    let mut total = Stats::default();
    let mut cases = 0u64;
    let mut seed = first_seed;
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    let like = bulk_zones();
    while total.steps < budget {
        seed = seed.wrapping_add(1);
        cases += 1;
        let (setup, events, stats, v) = run_case(seed, 200, true, &like);
        total.add(&stats);
        if let Some(v) = v
            && !found.contains_key(&v.class)
        {
            // Not shrunk: the zones' addresses differ from run to run.
            let text = describe(&setup, &events, &v, seed);
            eprintln!("\nCOUNTEREXAMPLE (wire, not shrunk)\n{text}");
            found.insert(v.class, text);
        }
    }
    eprintln!("\nlogin_adversarial_wire: {cases} cases from seed {first_seed:#x}, {total:?}");
    if let Ok(path) = std::env::var("OSS_ADV_OUT") {
        let mut text = format!("wire: cases {cases}, first seed {first_seed:#x}, {total:?}\n\n");
        for t in found.values() {
            text.push_str(t);
            text.push('\n');
        }
        let _ = std::fs::write(format!("{path}.wire"), text);
    }
    assert!(
        found.is_empty(),
        "{} class(es) of counterexample over the wire: {:?}",
        found.len(),
        found.keys().collect::<Vec<_>>()
    );
}
