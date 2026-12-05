//! Remembering the password: the start-up screen's side of `oss-credstore`.
//!
//! Every call to a password store is made away from the thread that draws. On
//! Windows and macOS they are quick; on Linux each one is a question put to the
//! desktop's keyring over its message bus, which can be slow, or can put a
//! prompt up and wait for the player. A screen that waited with it would freeze.
//!
//! What happens, and when:
//!
//! * **At start**, [`Vault::probe`] asks whether this machine has a store. Until
//!   it answers, and for good if it says no, the form has no Remember line.
//! * **One saved password for each name**, used for whichever zone is
//!   picked, as the original clients keep one ([`Login::account`]).
//! * **With a name and a zone filled in and the password box empty**,
//!   [`Recall`] asks the store for the name's saved password, and puts it in
//!   the box and ticks Remember if there is one. It never writes over
//!   anything typed. The box shows only stars, so a player may not see it was
//!   filled: the first key typed into a password put there this way replaces
//!   it rather than adding to it, and Backspace clears it. If the name or
//!   zone changes while it is still there untouched, it is taken out again,
//!   and the name's saved password offered for the name and zone now named.
//! * **Once the player has typed or deleted in the box**, it is theirs for that
//!   name ([`Login::typed_in`]), in every zone: the store never fills it again
//!   for that name on this form, however long it stands empty and however
//!   often the name or zone changes and changes back, as SubSpace put its
//!   saved password in the box once, at start, and never again. Only a login
//!   with that name that gets in, with Remember ticked, opens it again, once
//!   the store has saved the password it got in with: that is the one
//!   offered then. Another name the player has not typed for is offered its
//!   own saved password.
//! * **After a login that did not get in**, made after the saved password was
//!   offered, the form no longer offers it for that name in any zone
//!   ([`Login::came_back`]): a player who clears the box to try again gets an
//!   empty box, not the saved password back.
//! * **When the zone accepts the login** -- not before, so a mistyped password
//!   is never kept -- [`settle`] saves the password if Remember is ticked. An
//!   unticked box deletes nothing: only the player unticking it does.
//! * **Unticking** deletes the saved password at once.
//! * **When the store refuses** a save or a delete, the form says so on its
//!   error line ([`read_news`]); a password counts as saved only once the
//!   store has saved it.
//!
//! Log lines name the entry (the player name, `pilot`) and never the
//! password.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Mutex, Weak};
use std::time::{Duration, Instant};

use oss_credstore::{OpensWhenUsed, OsStore, PasswordStore, StoreError};

use super::input::Stroke;
use super::login::{Asked, Login, Settled};

/// How long the store has to say whether it is there before the client stops
/// waiting and carries on without it.
const PROBE_DEADLINE: Duration = Duration::from_secs(5);
/// How long the name and zone must stay as they are before the store is asked
/// about them, so that typing a name does not ask once per letter.
const SETTLE: Duration = Duration::from_millis(400);

/// This machine's password store, once it has said whether there is one.
pub enum Vault {
    /// Still asking, since `started`.
    Asking(Receiver<Option<Arc<dyn PasswordStore>>>, Instant),
    Ready(Arc<dyn PasswordStore>),
    /// No store, or none answered in time.
    None,
}

impl Vault {
    /// Asks, on a thread of its own, whether this machine has a password store.
    pub fn probe() -> Self {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("password-store".into())
            .spawn(move || {
                let _ = tx.send(offered(OsStore::open()));
            });
        match spawned {
            Ok(_) => Vault::Asking(rx, Instant::now()),
            Err(e) => {
                log::warn!("couldn't ask for a password store: {e}");
                Vault::None
            }
        }
    }

    /// Waits at most `within` for the answer, if it has not come yet: at exit,
    /// so a delete waiting for the store is not lost with the program.
    pub fn wait(&mut self, within: Duration) {
        if let Vault::Asking(rx, _) = self {
            *self = match rx.recv_timeout(within) {
                Ok(Some(store)) => Vault::Ready(store),
                Ok(None) | Err(_) => Vault::None,
            };
        }
    }

    /// Takes the answer, if it has come, or gives up once the deadline passes.
    pub fn poll(&mut self) {
        let Vault::Asking(rx, started) = self else {
            return;
        };
        *self = match rx.try_recv() {
            Ok(Some(store)) => {
                log::info!("password store found: Remember password is offered");
                Vault::ready(store)
            }
            Ok(None) | Err(TryRecvError::Disconnected) => Vault::None,
            Err(TryRecvError::Empty) if started.elapsed() > PROBE_DEADLINE => {
                log::info!("the password store did not answer in time; not offering to remember");
                Vault::None
            }
            Err(TryRecvError::Empty) => return,
        };
    }

    /// The store, found. Before anything else is asked of it, the entries
    /// older builds kept for each name in each zone are adopted, as the
    /// first job on the store's thread ([`adopt`]).
    pub fn ready(store: Arc<dyn PasswordStore>) -> Self {
        adopt(&store);
        Vault::Ready(store)
    }

    pub fn store(&self) -> Option<Arc<dyn PasswordStore>> {
        match self {
            Vault::Ready(s) => Some(Arc::clone(s)),
            _ => None,
        }
    }
}

/// The store to offer, from how this machine's vault opened at start.
///
/// A vault that opens is offered, and so is one that would not open because it
/// is locked or the player said no to its prompt: saying no is their choice,
/// not a missing feature. That one is opened when first used, when the vault
/// asks the player again ([`OpensWhenUsed`]); until it opens, each use fails
/// as a locked vault does, and the form says so. A machine with no vault is
/// offered nothing, and the form has no Remember line.
fn offered<S: PasswordStore + 'static>(
    opened: Result<Option<S>, StoreError>,
) -> Option<Arc<dyn PasswordStore>> {
    match opened {
        Ok(Some(s)) => Some(Arc::new(s)),
        Ok(None) => None,
        Err(e) if e.is_locked() => {
            log::info!("password store: {e}; offered, and opened when used");
            Some(Arc::new(OpensWhenUsed::os()))
        }
        Err(e) => {
            log::info!("password store: {e}");
            None
        }
    }
}

/// A job for the store, run off the drawing thread.
type Job = Box<dyn FnOnce() + Send>;

/// The one thread every store job runs on, in the order they were asked for.
///
/// One queue rather than a thread per job, because order matters: untick
/// (delete), then tick again and play (save), must not end with the delete
/// arriving last and the password gone. On Linux, where each call is a question
/// to the desktop's keyring that may take a while, two threads could finish
/// either way round.
///
/// Under test each test's thread has its own, so a test that holds its store's
/// answers -- a slow keyring, on purpose -- does not hold up another test's.
fn send(job: Job) -> bool {
    #[cfg(not(test))]
    {
        static QUEUE: std::sync::OnceLock<Option<Mutex<Sender<Job>>>> = std::sync::OnceLock::new();
        QUEUE
            .get_or_init(|| start().map(Mutex::new))
            .as_ref()
            .is_some_and(|q| q.lock().is_ok_and(|tx| tx.send(job).is_ok()))
    }
    #[cfg(test)]
    {
        thread_local! {
            static QUEUE: Option<Sender<Job>> = start();
        }
        QUEUE.with(|q| q.as_ref().is_some_and(|tx| tx.send(job).is_ok()))
    }
}

/// Starts the store's thread: it runs each job sent to it, in order, until
/// the sender is gone.
fn start() -> Option<Sender<Job>> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("password-store".into())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                job();
            }
        })
        .map_err(|e| log::warn!("couldn't start the password store's thread: {e}"))
        .ok()?;
    Some(tx)
}

/// Runs `job` with the store on the store's own thread, after any job asked for
/// before it, so the screen never waits. The answer says when it has finished:
/// the screen ignores it, and a test waits on it.
fn in_background(
    store: &Arc<dyn PasswordStore>,
    job: impl FnOnce(&dyn PasswordStore) + Send + 'static,
) -> Receiver<()> {
    let (done, finished) = mpsc::channel();
    let store = Arc::clone(store);
    #[cfg(test)]
    let (abandoned, asked_at) =
        ABANDONED.with(|a| (Arc::clone(a), a.load(std::sync::atomic::Ordering::SeqCst)));
    let job: Job = Box::new(move || {
        #[cfg(test)]
        if abandoned.load(std::sync::atomic::Ordering::SeqCst) != asked_at {
            return;
        }
        job(store.as_ref());
        let _ = done.send(());
    });
    if !send(job) {
        log::warn!("couldn't reach the password store");
    }
    finished
}

#[cfg(test)]
thread_local! {
    /// Raised by [`abandon_pending`]: a job asked for before it, and not yet
    /// begun, is never run.
    static ABANDONED: Arc<std::sync::atomic::AtomicU64> = Arc::default();
}

/// Drops every store job this thread has asked for that has not begun, as a
/// program that ends with its store not answering never runs them. A test of
/// such an end calls it; the job already under way, if any, runs on.
#[cfg(test)]
pub fn abandon_pending() {
    ABANDONED.with(|a| a.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
}

/// Waits, at most `within`, for every store job asked for so far to finish:
/// before the program exits, so a delete asked for in its last frame is not
/// lost with it.
pub fn finish_pending(within: Duration) {
    let (done, finished) = mpsc::channel::<()>();
    let job: Job = Box::new(move || {
        let _ = done.send(());
    });
    if send(job) {
        let _ = finished.recv_timeout(within);
    }
}

/// What a store job has to tell the form, for the store it ran on.
enum News {
    /// The password was saved for the account.
    Saved { who: String, password: String },
    /// The store refused what was asked of it: the words for the form.
    Refused(String),
    /// The store would not delete the account's saved password (`true`), or
    /// now has (`false`) ([`Login::delete_owed`]).
    Owed { who: String, owed: bool },
}

/// News from a store job not yet read by a form.
struct Waiting {
    /// The store it came from, so a form reads only its own. A `Weak` rather
    /// than an address: it keeps the address from being handed to another
    /// store while the news waits.
    store: Weak<dyn PasswordStore>,
    news: News,
    /// A refusal already said in the game ([`refusals_for_the_game`]).
    said_in_game: bool,
}

static NEWS: Mutex<Vec<Waiting>> = Mutex::new(Vec::new());

fn tell(store: &Weak<dyn PasswordStore>, news: News) {
    let mut all = NEWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.retain(|w| w.store.strong_count() > 0);
    all.push(Waiting {
        store: store.clone(),
        news,
        said_in_game: false,
    });
}

/// The words of each refusal from `store`'s jobs not yet said in the game,
/// each given once. A player who leaves from the game never sees the form,
/// so a save refused as the game was entered is said there too. The news
/// stays for the form ([`read_news`]): coming back to it, the player finds
/// it on the error line as well.
pub fn refusals_for_the_game(store: &Arc<dyn PasswordStore>) -> Vec<String> {
    let mine = Arc::downgrade(store);
    let mut all = NEWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.iter_mut()
        .filter(|w| Weak::ptr_eq(&w.store, &mine))
        .filter_map(|w| match &w.news {
            News::Refused(said) if !w.said_in_game => {
                w.said_in_game = true;
                Some(said.clone())
            }
            _ => None,
        })
        .collect()
}

/// Brings the form up to date with what `store`'s jobs have done since it last
/// looked: a refused save or delete goes on the form's error line, and a
/// password saved is marked as the saved one if the box still holds it for
/// the same name, and nothing has asked to delete it since
/// ([`Login::labels_when_saved`]). Until then it is not: a wrong-password refusal of
/// it deletes the saved one only if it is the same ([`forget_if_refused`]).
/// A save is also what opens a box the player cleared to the store again
/// ([`Login::saved`]).
pub fn read_news(store: &Arc<dyn PasswordStore>, login: &mut Login) {
    let mine = Arc::downgrade(store);
    let news: Vec<News> = {
        let mut all = NEWS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mine, others) = std::mem::take(&mut *all)
            .into_iter()
            .partition(|w| Weak::ptr_eq(&w.store, &mine));
        *all = others;
        mine.into_iter().map(|w| w.news).collect()
    };
    for n in news {
        match n {
            News::Saved { who, password } => {
                login.saved(&who);
                // Only a save nothing has asked to delete since labels it.
                if login.labels_when_saved.as_ref() == Some(&who) {
                    login.labels_when_saved = None;
                    if login.account().as_ref() == Some(&who) && login.password == password {
                        login.saved_in_box = true;
                        login.cut_in_box = false;
                    }
                }
            }
            News::Owed { who, owed } => {
                login.delete_owed.retain(|w| *w != who);
                if owed {
                    login.delete_owed.push(who);
                }
            }
            News::Refused(said) => {
                login.error = Some(match login.error.take() {
                    Some(e) if e.ends_with('.') => format!("{e} {said}"),
                    Some(e) => format!("{e}. {said}"),
                    None => said,
                });
            }
        }
    }
}

/// Adopts the entries older builds kept for each name in each zone into one
/// for each name, where they all hold the same password
/// ([`oss_credstore::adopt_zone_entries`]). The log line gives counts, never
/// a name or a password.
pub fn adopt(store: &Arc<dyn PasswordStore>) -> Receiver<()> {
    in_background(store, |s| match oss_credstore::adopt_zone_entries(s) {
        Ok(done) if done == oss_credstore::Adopted::default() => {}
        Ok(done) => log::info!(
            "saved passwords kept for each zone by an older version: {} name(s) adopted, \
             {} replaced by the name's own, {} kept because they differ, \
             {} left for the store to answer next time",
            done.adopted,
            done.superseded,
            done.differing,
            done.failed
        ),
        Err(e) => log::info!("couldn't look for saved passwords an older version kept: {e}"),
    })
}

/// Where a store job settles the delete-owed note for a name
/// ([`Login::delete_owed`]): the form's open deletes, `login.ini`, and
/// whether the form noted this one before asking ([`Login::note_deletes`]).
pub struct Note {
    pub asked: Asked,
    pub file: Option<PathBuf>,
    /// The form noted this request as owed before asking: an untick, a
    /// refusal, a new password from the game. A start's retry of an owed
    /// delete was noted at an earlier start.
    pub opened: bool,
}

impl Note {
    /// For a delete or check `login` has noted ([`Login::note_deletes`]).
    pub fn opened(login: &Login) -> Self {
        Self {
            asked: login.asked.clone(),
            file: login.file.clone(),
            opened: true,
        }
    }

    /// For a request `login` did not note: a start's retry, a save.
    fn unopened(login: &Login) -> Self {
        Self {
            opened: false,
            ..Self::opened(login)
        }
    }

    /// For a request no form made, with no `login.ini`.
    #[cfg(test)]
    pub fn none() -> Self {
        Self {
            asked: Asked::default(),
            file: None,
            opened: false,
        }
    }
}

/// Deletes the saved password for `who`, as unticking Remember asks, and any
/// an older build kept for that name in each zone
/// ([`oss_credstore::forget_name`]).
///
/// The delete was noted as owed before it was asked for, in `login.ini` and
/// on the form ([`Login::delete_owed`]). One that goes through ends the note;
/// one the store refuses keeps it, until a later one goes through or a
/// password is saved for the name after a login with it gets in ([`settle`]).
pub fn forget(store: &Arc<dyn PasswordStore>, who: String, note: Note) -> Receiver<()> {
    let news = Arc::downgrade(store);
    in_background(store, move |s| match oss_credstore::forget_name(s, &who) {
        Ok(()) => {
            log::info!("forgot the saved password for {who}");
            owe(&news, &note, &who, Settled::Gone);
        }
        Err(e) => {
            log::warn!("couldn't forget the saved password for {who}: {e}");
            owe(&news, &note, &who, Settled::Failed);
            tell(
                &news,
                News::Refused(format!("Couldn't delete the saved password: {e}.")),
            );
        }
    })
}

/// Settles the delete-owed note for `who` as the store's answer leaves it
/// ([`Asked::settle`]), in `login.ini` and for the form.
fn owe(news: &Weak<dyn PasswordStore>, note: &Note, who: &str, settled: Settled) {
    if let Some(owed) = note
        .asked
        .settle(note.file.as_deref(), who, note.opened, settled)
    {
        tell(
            news,
            News::Owed {
                who: who.to_string(),
                owed,
            },
        );
    }
}

/// Asks the store again for the deletes owed when this run started
/// ([`Login::owed_at_start`]), once a run, before anything is looked up or
/// saved: the first form with a store does it, or a login that gets in
/// before one ([`settle`] comes after). Until one goes through the name's box
/// is never filled. A note this run has written is not one of them: it waits
/// for its own request, a check perhaps, which would find nothing to delete.
pub fn retry_owed(
    login: &mut Login,
    mut recall: Option<&mut Recall>,
    store: &Arc<dyn PasswordStore>,
) {
    if std::mem::replace(&mut login.owed_retried, true) {
        return;
    }
    for who in login.owed_at_start.clone() {
        if let Some(recall) = recall.as_deref_mut() {
            recall.forgot(&who);
        }
        forget(store, who, Note::unopened(login));
    }
}

/// Deletes the saved password for `who` if it is `refused` -- whole, or cut to
/// what the box holds -- which the zone picked has just refused as wrong. A
/// different saved password is left: the zone said nothing about it.
///
/// The check was noted as owed before it was asked for, as a delete is
/// ([`forget`]). One the store cannot make -- it cannot read the saved
/// password, or the name has none and an older entry holding the refused one
/// will not go -- stays owed: the next start deletes the name's saved password
/// rather than offer one that may be the refused one, a second wrong try. If
/// it was the right one, it is typed once more. A saved password that is
/// another one is never owed: an older entry cannot be adopted over it.
pub fn forget_if_refused(
    store: &Arc<dyn PasswordStore>,
    who: String,
    refused: String,
    note: Note,
) -> Receiver<()> {
    let news = Arc::downgrade(store);
    let news_owed = news.clone();
    let refused_delete = move |e: oss_credstore::StoreError| {
        tell(
            &news,
            News::Refused(format!(
                "Couldn't delete the saved password the zone refused: {e}."
            )),
        );
    };
    let is_refused = move |saved: &str| {
        saved
            .chars()
            .take(super::login::MAX_PASSWORD)
            .eq(refused.chars())
    };
    in_background(store, move |s| match s.load(&who) {
        Ok(Some(saved)) if is_refused(&saved) => match oss_credstore::forget_name(s, &who) {
            Ok(()) => {
                log::info!("forgot the saved password for {who}: the zone refused it");
                owe(&news_owed, &note, &who, Settled::Gone);
            }
            Err(e) => {
                log::warn!("couldn't forget the saved password for {who}: {e}");
                owe(&news_owed, &note, &who, Settled::Failed);
                refused_delete(e);
            }
        },
        // The name's own saved password is another, or there is none: an
        // entry an older version kept for the name in a zone may still hold
        // the refused one. With none of its own a later start would adopt it,
        // so one that will not go is owed. With one of its own it never can
        // be, and the right password is not deleted for a mistyped one.
        Ok(own) => {
            let settled = match oss_credstore::forget_older_holding(s, &who, &is_refused) {
                Ok(()) => Settled::Clean,
                Err(e) => {
                    log::warn!("couldn't forget an older saved password for {who}: {e}");
                    refused_delete(e);
                    if own.is_some() {
                        Settled::Clean
                    } else {
                        Settled::Failed
                    }
                }
            };
            owe(&news_owed, &note, &who, settled);
        }
        Err(e) => {
            log::warn!("couldn't read the saved password for {who}: {e}");
            owe(&news_owed, &note, &who, Settled::Failed);
            refused_delete(e);
        }
    })
}

/// The zone has accepted the login made from `login`: keep the password if
/// Remember is ticked.
///
/// Saved, it ends a delete owed for the name ([`Login::delete_owed`]): the
/// password the delete was owed for has been replaced by one a zone has just
/// let in, and the name's older entries cannot come back over its own.
///
/// An unticked box deletes nothing. A player who typed before the store had
/// looked, so that it never filled the box or ticked Remember, would otherwise
/// lose a saved password by logging in with it; only unticking deletes one.
pub fn settle(store: &Arc<dyn PasswordStore>, login: &Login) -> Option<Receiver<()>> {
    if !login.vault_shown() || !login.remember || login.password.is_empty() {
        return None;
    }
    let who = login.account()?;
    let password = login.password.clone();
    let note = Note::unopened(login);
    let news = Arc::downgrade(store);
    Some(in_background(store, move |s| {
        match s.save(&who, &password) {
            Ok(()) => {
                log::info!("saved the password for {who}");
                owe(&news, &note, &who, Settled::Gone);
                tell(&news, News::Saved { who, password });
            }
            Err(e) => {
                log::warn!("couldn't save the password for {who}: {e}");
                tell(
                    &news,
                    News::Refused(format!("Couldn't save the password: {e}.")),
                );
            }
        }
    }))
}

/// The store's answer for one account: its saved password or none, or `Err`
/// when it could not be read.
type Answer = Result<Option<String>, ()>;

/// Fills in a saved password on the start-up screen.
///
/// What the box holds and why lives on the [`Login`], which goes with the form
/// to the connecting screen and back. This holds only what the store said and
/// when, for the screen it belongs to.
#[derive(Default)]
pub struct Recall {
    /// The store's entry for the name on the form now, and since when.
    watching: Option<(String, Instant)>,
    /// The account last asked about, so it is asked once.
    asked: Option<String>,
    /// An answer on its way.
    pending: Option<(String, Receiver<Answer>)>,
    /// An account the store could not be read for, this time it was asked.
    unreadable: Option<String>,
    /// The store's answer for an account: its saved password, or none.
    found: Option<(String, Option<String>)>,
    /// When the store last filled the box, and ticked Remember with it.
    filled_at: Option<Instant>,
}

impl Recall {
    /// One frame's worth: notices a new name or zone, asks once it has stopped
    /// changing, and fills the box when there is a saved password for it.
    pub fn tick(&mut self, login: &mut Login, store: &Arc<dyn PasswordStore>, now: Instant) {
        self.follow(login);

        if let Some((asked_for, rx)) = &self.pending {
            match rx.try_recv() {
                Ok(Ok(found)) => {
                    self.found = Some((asked_for.clone(), found));
                    self.pending = None;
                }
                Ok(Err(())) => {
                    self.unreadable = Some(asked_for.clone());
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => self.pending = None,
                Err(TryRecvError::Empty) => {}
            }
        }

        let Some(who) = login.account() else {
            self.watching = None;
            return;
        };
        let since = match &self.watching {
            Some((w, since)) if *w == who => *since,
            _ => {
                self.watching = Some((who, now));
                return;
            }
        };
        // A box the player has typed or deleted in, for the name the
        // form names now, is theirs: never filled, however long it stands
        // empty, nor when the name or zone changes and changes back, until the
        // store has saved a password a login to them got in with. A player who
        // clears a saved password to type the right one must not have the old
        // one put back, one Enter from a wrong try.
        if now.duration_since(since) < SETTLE
            || !login.password.is_empty()
            || login.closed.contains(&who)
            || (login.typed_for.is_some() && login.typed_for == login.place())
            || login.typed_in.contains(&who)
            || login.delete_owed.contains(&who)
        {
            return;
        }
        if let Some((answered, saved)) = &self.found
            && *answered == who
        {
            if let Some(password) = saved {
                // The box holds at most what a login can send. A saved password
                // longer than that -- from an older build, which kept up to 64
                // characters -- is cut, and the form says so: the player may
                // know it as something else, and only what fits will go.
                let max = super::login::MAX_PASSWORD;
                let cut = password.chars().count() > max;
                login.password = password.chars().take(max).collect();
                login.remember = true;
                login.recall_here();
                login.saved_in_box = !cut;
                login.cut_in_box = cut;
                if cut {
                    login.error = Some(format!(
                        "Your saved password is longer than a login can carry: only its first {max} characters will be sent"
                    ));
                }
                self.filled_at = Some(now);
                login.offered = Some(who.clone());
                login.remember_for = Some(who);
            }
            return;
        }
        if self.asked.as_ref() == Some(&who) || self.pending.is_some() {
            return;
        }
        self.asked = Some(who.clone());
        let (tx, rx) = mpsc::channel();
        let asking = who.clone();
        in_background(store, move |s| {
            let found = s.load(&asking).map_err(|e| {
                log::info!("couldn't read a saved password for {asking}: {e}");
            });
            let _ = tx.send(found);
        });
        self.pending = Some((who, rx));
    }

    /// The player has unticked Remember for `who`, and its saved password is
    /// being deleted: neither the copy held here nor an answer still on its way
    /// may bring it back, and the store is not asked about it again. (Were it
    /// asked again after a move to another name or zone and back, the delete,
    /// queued first on the store's one thread, would already have happened.)
    pub fn forgot(&mut self, who: &str) {
        if self.found.as_ref().is_some_and(|(w, _)| w == who) {
            self.found = None;
        }
        if self.pending.as_ref().is_some_and(|(w, _)| w == who) {
            self.pending = None;
        }
        self.asked = Some(who.to_string());
    }

    /// Takes a saved password back out of the box when the form no longer
    /// names the account it was saved for, if the player has not typed over
    /// it; and takes off a Remember tick set for another account. Says whether
    /// the box was emptied.
    ///
    /// Called every frame, and again at the moment of Play: the zone can change
    /// and Play be pressed in the same frame -- Enter on a zone in the list
    /// picks it and plays at once -- and without the second call the password
    /// saved for the old zone went to the new one, and was then filed under
    /// the new zone's name if it let us in.
    ///
    /// What the player typed is never taken out: it is theirs, whichever zone
    /// they then pick. A box the player cleared stays theirs for that name and
    /// zone, whatever is named in between ([`Login::typed_in`]).
    pub fn follow(&mut self, login: &mut Login) -> bool {
        let who = login.account();
        let here = login.place();
        if login.typed_for.is_some() && login.typed_for != here {
            login.typed_for = None;
        }
        if let Some(set_for) = &login.remember_for
            && who.as_ref() != Some(set_for)
        {
            login.remember = false;
            login.remember_for = None;
        }
        // The command line's password, given with no name, belongs to the
        // zone it was given with.
        if login
            .given_for_zone
            .as_ref()
            .is_some_and(|zone| *zone != login.server)
        {
            login.password.clear();
            login.given_for_zone = None;
            login.recalled = None;
            return true;
        }
        match &login.recalled {
            Some(filled) if here.as_ref() != Some(filled) => {
                login.password.clear();
                login.recalled = None;
                login.saved_in_box = false;
                login.cut_in_box = false;
                login.given_for_zone = None;
                true
            }
            _ => false,
        }
    }

    /// What the store said about the account the form names now: `Some(true)`
    /// when its saved password is in the box, `Some(false)` when there is none
    /// to offer -- nothing saved, or a box the store does not fill: closed by a
    /// refusal, or the player's ([`Login::typed_in`]) -- and `None` while it
    /// has not been asked or is still answering. A Play on a box the player
    /// cleared is therefore never held for the store: it asks for a password
    /// at once.
    pub fn answer_for(&self, login: &Login) -> Option<bool> {
        let who = login.account()?;
        let here = login.place();
        if here.is_some() && login.recalled == here {
            return Some(true);
        }
        if login.closed.contains(&who)
            || (here.is_some() && login.typed_for == here)
            || login.typed_in.contains(&who)
            || login.delete_owed.contains(&who)
        {
            return Some(false);
        }
        if let Some((answered, saved)) = &self.found
            && *answered == who
        {
            // A saved password not in the box for this zone yet -- the zone
            // has just changed, and it was taken out with the old one -- goes
            // in at the store's next look, this frame or the next.
            return if saved.is_some() { None } else { Some(false) };
        }
        let answering = self.pending.as_ref().is_some_and(|(w, _)| *w == who);
        (self.asked.as_ref() == Some(&who) && !answering).then_some(false)
    }

    /// Whether the store answered the account the form names now with an
    /// error rather than a saved password or none. A Play with the box still
    /// empty says so, rather than that nothing was saved.
    pub fn unreadable(&self, login: &Login) -> bool {
        login
            .account()
            .is_some_and(|who| self.unreadable.as_ref() == Some(&who))
    }

    /// Whether the store filled the box, and ticked Remember, in the last
    /// moment: a click or Space on Remember then was aimed at the box as it was
    /// before, unticked, and must not untick -- and delete -- what the store has
    /// just put there.
    pub fn just_filled(&self, now: Instant) -> bool {
        self.filled_at
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(750))
    }

    /// Whether the store is still looking something up.
    #[cfg(test)]
    pub fn looking(&self) -> bool {
        self.pending.is_some()
    }
}

/// The store's entry for the form's name, once a zone is picked too.
fn account_of(login: &Login) -> Option<String> {
    login.account()
}

/// How long a Play waits for the store to look up a saved password before it
/// goes ahead without one. Past the store's own deadline for saying whether it
/// is there, plus the pause before a lookup and the lookup itself.
pub const HOLD_LIMIT: Duration = Duration::from_secs(8);

/// A Play the player pressed, held back until the saved password has been
/// looked up. Nothing else makes one: no Play goes without a key or a click.
///
/// Without it, Play pressed in the moment between the form appearing and the
/// store answering -- the store is asked off the drawing thread, after the name
/// and zone have stood still for a moment -- connected with an empty password
/// although one was saved for that very name, and the zone refused it.
#[derive(Debug, Clone)]
pub struct Hold {
    pub until: Instant,
    /// The name and zone the Play was made for ([`Login::place`]). A Play
    /// waiting for the saved password does not go to another zone or name:
    /// if they change, the Play is dropped and the player presses it again.
    pub account: Option<String>,
}

/// What a held Play does this frame. Once the store has answered, or has
/// been waited for long enough, it goes ahead with the form as it is: an
/// empty box is then refused by the form, which never sends one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Wait,
    Play,
}

impl Hold {
    /// Whether this frame's keys or click take the form back from a waiting
    /// Play: any key going down, or a click. The OS repeating a key still held
    /// is not one, or a held Enter would cancel its own Play.
    ///
    /// A repeat that types or deletes does take it back: it changes the box
    /// the Play would send.
    pub fn interrupted(clicked: bool, strokes: &[Stroke]) -> bool {
        clicked
            || strokes.iter().any(|s| {
                !s.repeat
                    || s.text.is_some_and(|c| !c.is_control())
                    || s.key == Some(winit::keyboard::KeyCode::Backspace)
            })
    }

    pub fn new(now: Instant, account: Option<String>) -> Self {
        Self {
            until: now + HOLD_LIMIT,
            account,
        }
    }

    /// Whether a Play with this form would be held back at all: only with the
    /// password box empty, a name to look up and a zone picked, and a store that is
    /// there or still saying whether it is.
    pub fn needed(login: &Login, recall: &Recall, vault: &Vault) -> bool {
        login.password.is_empty()
            && account_of(login).is_some()
            && !matches!(vault, Vault::None)
            && recall.answer_for(login).is_none()
    }

    /// Decides, from the store and the form as they are now.
    pub fn verdict(&self, login: &Login, recall: &Recall, vault: &Vault, now: Instant) -> Verdict {
        // A password in the box, recalled or typed, is what Play wanted.
        if !login.password.is_empty() {
            return Verdict::Play;
        }
        // Nothing to look up, or nowhere to look it up: there is no saved one.
        if account_of(login).is_none() || matches!(vault, Vault::None) {
            return Verdict::Play;
        }
        match recall.answer_for(login) {
            Some(_) => Verdict::Play,
            None if now >= self.until => {
                log::info!("the password store did not answer in time");
                Verdict::Play
            }
            None => Verdict::Wait,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oss_credstore::{MemoryStore, account};

    /// A vault that will not open at start because it is locked, or the
    /// player said no to its prompt, is still offered: the tickbox stays, and
    /// it is opened when used. One that is not there is not offered.
    #[test]
    fn a_locked_vault_is_offered_and_a_missing_one_is_not() {
        let locked = {
            let m = MemoryStore::default();
            m.lock(true);
            m.load("x").expect_err("locked")
        };
        assert!(locked.is_locked());
        assert!(offered::<MemoryStore>(Err(locked)).is_some(), "locked");
        assert!(offered::<MemoryStore>(Ok(None)).is_none(), "none");
        assert!(offered(Ok(Some(MemoryStore::default()))).is_some(), "open");
    }

    const SECRET: &str = "s3cret-for-tests";

    fn form(store: bool) -> Login {
        let mut l = Login::default();
        l.name = "Pilot".into();
        l.server = "zone.example:5000".into();
        l.set_vault(store);
        l
    }

    /// Waits for the background threads, ticking as the screen would.
    fn tick_until(
        recall: &mut Recall,
        l: &mut Login,
        store: &Arc<dyn PasswordStore>,
        done: impl Fn(&Login) -> bool,
    ) {
        let start = Instant::now();
        let mut now = start;
        while !done(l) && start.elapsed() < Duration::from_secs(5) {
            now += SETTLE;
            recall.tick(l, store, now);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for a background job to finish.
    fn join(job: Option<Receiver<()>>) {
        job.expect("a job was asked for")
            .recv_timeout(Duration::from_secs(5))
            .expect("and finished");
    }

    fn kept(store: &MemoryStore, who: &str) -> Option<String> {
        store.load(who).expect("readable")
    }

    /// Ticked and accepted: saved. Unticked and accepted: nothing happens, and
    /// a password saved before is still there -- only unticking deletes one.
    /// And `settle` is only ever called once the zone has accepted, so a
    /// refused login -- a mistyped password -- is never kept.
    #[test]
    fn the_zone_accepting_is_what_saves_it() {
        let mem = Arc::new(MemoryStore::default());
        let store: Arc<dyn PasswordStore> = mem.clone();
        let who = account("Pilot").expect("a name");

        let mut l = form(true);
        l.password = SECRET.into();
        assert!(!l.remember, "unticked to begin with");
        assert!(settle(&store, &l).is_none(), "nothing to do");
        assert_eq!(kept(&mem, &who), None);

        l.remember = true;
        join(settle(&store, &l));
        assert_eq!(kept(&mem, &who).as_deref(), Some(SECRET));

        l.remember = false;
        l.password = "typed-before-the-store-looked".into();
        assert!(settle(&store, &l).is_none(), "nothing to do");
        assert_eq!(
            kept(&mem, &who).as_deref(),
            Some(SECRET),
            "an unticked box deletes nothing"
        );
    }

    /// Unticking deletes the saved password at once, without waiting to play.
    #[test]
    fn unticking_forgets_at_once() {
        let mem = Arc::new(MemoryStore::default());
        let store: Arc<dyn PasswordStore> = mem.clone();
        let who = account("Pilot").expect("a name");
        mem.save(&who, SECRET).expect("saved");
        let mut l = form(true);
        l.remember = true;
        l.toggle_remember();
        let asked = l.take_forget().expect("asked to forget");
        assert_eq!(asked, who);
        join(Some(forget(&store, asked, Note::none())));
        assert_eq!(kept(&mem, &who), None);
    }

    /// A saved password fills an empty box and ticks Remember; it never writes
    /// over a password being typed; and it leaves again if the name changes.
    #[test]
    fn a_saved_password_fills_an_empty_box_only() {
        let mem = Arc::new(MemoryStore::default());
        let store: Arc<dyn PasswordStore> = mem.clone();
        mem.save(&account("Pilot").expect("a name"), SECRET)
            .expect("saved");

        let mut l = form(true);
        let mut recall = Recall::default();
        tick_until(&mut recall, &mut l, &store, |l| !l.password.is_empty());
        assert_eq!(l.password, SECRET);
        assert!(l.remember);

        // The name changes: that password was someone else's.
        l.name = "Another".into();
        recall.tick(&mut l, &store, Instant::now());
        assert!(l.password.is_empty());
        assert!(!l.remember);

        // Typed first: left alone.
        let mut l = form(true);
        l.password = "typed".into();
        let mut recall = Recall::default();
        let start = Instant::now();
        for i in 1..20u32 {
            recall.tick(&mut l, &store, start + SETTLE * i);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(l.password, "typed");
    }

    /// Play pressed before the store has answered waited for nothing and sent
    /// an empty password, although one was saved for that very name.
    /// It now waits for the saved one and plays with it.
    #[test]
    fn play_waits_for_the_saved_password() {
        let mem = Arc::new(MemoryStore::default());
        let store: Arc<dyn PasswordStore> = mem.clone();
        mem.save(&account("Pilot").expect("a name"), SECRET)
            .expect("saved");
        let vault = Vault::Ready(Arc::clone(&store));
        let mut l = form(true);
        let mut recall = Recall::default();
        let start = Instant::now();

        assert!(
            Hold::needed(&l, &recall, &vault),
            "Play with an empty box before the store has answered is held"
        );
        let hold = Hold::new(start, None);
        assert_eq!(hold.verdict(&l, &recall, &vault, start), Verdict::Wait);
        tick_until(&mut recall, &mut l, &store, |l| !l.password.is_empty());
        assert_eq!(hold.verdict(&l, &recall, &vault, start), Verdict::Play);
        assert_eq!(l.password, SECRET, "and plays with the saved password");
        assert!(!Hold::needed(&l, &recall, &vault));
    }

    /// Nothing saved: a Play the player pressed goes ahead with the box as it
    /// is, which the form then refuses as empty.
    #[test]
    fn with_nothing_saved_the_player_plays() {
        let mem = Arc::new(MemoryStore::default());
        let store: Arc<dyn PasswordStore> = mem.clone();
        let vault = Vault::Ready(Arc::clone(&store));
        let mut l = form(true);
        let mut recall = Recall::default();
        let start = Instant::now();
        let mut now = start;
        while recall.answer_for(&l).is_none() && start.elapsed() < Duration::from_secs(5) {
            now += SETTLE;
            recall.tick(&mut l, &store, now);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            recall.answer_for(&l),
            Some(false),
            "asked, and nothing saved"
        );
        assert!(
            !Hold::needed(&l, &recall, &vault),
            "nothing left to wait for"
        );
        let play = Hold::new(start, None);
        assert_eq!(play.verdict(&l, &recall, &vault, start), Verdict::Play);
    }

    /// No store on this machine: nothing is held.
    #[test]
    fn with_no_store_nothing_is_held() {
        let l = form(false);
        let recall = Recall::default();
        let now = Instant::now();
        assert!(!Hold::needed(&l, &recall, &Vault::None));
        assert_eq!(
            Hold::new(now, None).verdict(&l, &recall, &Vault::None, now),
            Verdict::Play
        );
    }

    /// A store that never answers holds Play for [`HOLD_LIMIT`] and no longer.
    #[test]
    fn a_store_that_never_answers_is_waited_for_only_so_long() {
        let (_still_asking, rx) = mpsc::channel();
        let vault = Vault::Asking(rx, Instant::now());
        let l = form(false);
        let recall = Recall::default();
        let start = Instant::now();
        assert!(Hold::needed(&l, &recall, &vault));
        let hold = Hold::new(start, None);
        assert_eq!(hold.verdict(&l, &recall, &vault, start), Verdict::Wait);
        assert_eq!(
            hold.verdict(&l, &recall, &vault, start + HOLD_LIMIT),
            Verdict::Play
        );
    }

    /// A key going down takes the form back from a waiting Play, so a
    /// character typed while it waits is not sent as the whole password. The
    /// OS repeating the Enter that started it does not.
    #[test]
    fn a_waiting_play_gives_way_to_the_next_key_only() {
        use winit::keyboard::KeyCode;
        assert!(Hold::interrupted(false, &[Stroke::text('x')]));
        assert!(Hold::interrupted(false, &[Stroke::press(KeyCode::Enter)]));
        assert!(Hold::interrupted(true, &[]));
        assert!(!Hold::interrupted(
            false,
            &[Stroke::press(KeyCode::Enter).repeated(true)]
        ));
        assert!(Hold::interrupted(
            false,
            &[Stroke::press(KeyCode::KeyX).typing('x').repeated(true)]
        ));
        assert!(Hold::interrupted(
            false,
            &[Stroke::press(KeyCode::Backspace).repeated(true)]
        ));
        assert!(!Hold::interrupted(false, &[]));
    }

    /// Waiting for the store's jobs to finish waits for one still running,
    /// and no longer than asked.
    #[test]
    fn finishing_waits_for_queued_jobs() {
        let mem = Arc::new(MemoryStore::default());
        let store: Arc<dyn PasswordStore> = mem.clone();
        let who = account("Pilot").expect("a name");
        let w = who.clone();
        in_background(&store, move |s| {
            std::thread::sleep(Duration::from_millis(100));
            s.save(&w, SECRET).expect("saved");
        });
        finish_pending(Duration::from_secs(5));
        assert_eq!(kept(&mem, &who).as_deref(), Some(SECRET));
    }

    /// No store, no line: the form is the six lines it always was, and Tab never
    /// lands on a Remember that is not drawn.
    #[test]
    fn no_store_no_line() {
        use super::super::login::Field;
        let mut l = form(false);
        assert!(!l.fields().contains(&Field::Remember));
        for _ in 0..20 {
            l.focus += 1;
            assert_ne!(l.focused(), Field::Remember);
        }
        l.toggle_remember();
        assert!(!l.remember, "nothing to tick");

        let l = form(true);
        let fields = l.fields();
        let at = fields.iter().position(|f| *f == Field::Remember);
        assert_eq!(at, Some(2), "under the password");
    }
}
