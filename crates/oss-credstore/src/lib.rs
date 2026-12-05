//! Remembers a player's password in the operating system's own credential store.
//!
//! **Where the password goes:** Windows Credential Manager, the macOS Keychain,
//! or on Linux whatever keyring the desktop provides through the Secret Service
//! (GNOME Keyring, KWallet). Nowhere else -- not the settings file, not
//! `login.ini`, not a file of our own -- and on a machine with none of those it
//! is not stored at all, and the client offers no tickbox. Using the system's
//! own vault means a player can always see and delete the entry with tools they
//! already have. There is one entry for each player name, used for whichever
//! zone is picked, as the original clients keep one password ([`account`]):
//! Windows Credential Manager lists it as `name.Open SubSpace`, and the macOS
//! Keychain under [`SERVICE`], with the name as its account.
//!
//! **What never happens:** a password is never logged, printed or put in an
//! error message. Every type here that could hold one writes its own `Debug`.
//! The vault crates underneath log their own activity at debug level, so the
//! client turns their logging off entirely ([`QUIET_MODULES`]) rather than
//! trusting what each of them chooses to print.
//!
//! The screen code talks to [`PasswordStore`], so it can be tested against
//! [`MemoryStore`] without touching a real vault.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};

/// The service every entry is filed under in the system's vault, which is what
/// a player looks for to find or delete it. On Windows it ends the entry's
/// name, `name.Open SubSpace`; in the macOS Keychain it is the entry's name,
/// with the player's name as its account.
pub const SERVICE: &str = "Open SubSpace";

/// Modules whose logging the client switches off, whatever the log level asks
/// for: the vault crates log the credentials they handle, and what each one
/// prints is theirs to change in any release.
pub const QUIET_MODULES: &[&str] = &[
    "keyring_core",
    "windows_native_keyring_store",
    "apple_native_keyring_store",
    "zbus_secret_service_keyring_store",
    "secret_service",
    "zbus",
];

/// The entry name for a player: the name in lower case, because SubSpace
/// names are not case-sensitive. The same entry serves every zone.
///
/// `None` for a name with nothing in it, or with a `:` in it, which no zone
/// can receive. That keeps these entries apart from the ones older builds
/// kept for each name in each zone, `name@host:port`, whose names always
/// hold a `:` ([`zone_entry_name`]).
pub fn account(name: &str) -> Option<String> {
    let name = name.trim().to_lowercase();
    (!name.is_empty() && !name.contains(':')).then_some(name)
}

/// The player name an entry kept by an older build was filed under, when
/// `entry` is one: those kept one password for each name in each zone, as
/// `name@host:port`. `None` for an entry of this build's own ([`account`]).
pub fn zone_entry_name(entry: &str) -> Option<&str> {
    let (name, zone) = entry.rsplit_once('@')?;
    (!name.is_empty() && zone.contains(':')).then_some(name)
}

/// Why a vault could not do what was asked. It carries a description and never
/// the password: it is built only from the kind of failure, and from the
/// operating system's own message where there is one.
#[derive(Clone, PartialEq, Eq)]
pub struct StoreError(String);

impl StoreError {
    /// The vault is there but would not open: locked, or the player said no to
    /// its prompt. Unlike "no vault", that is the player's choice, so the tickbox
    /// stays on screen.
    pub fn is_locked(&self) -> bool {
        self.0.starts_with(LOCKED)
    }
}

const LOCKED: &str = "the password store is locked or refused access";

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StoreError({:?})", self.0)
    }
}

impl std::error::Error for StoreError {}

impl From<keyring_core::Error> for StoreError {
    /// Each kind of failure in words. Deliberately not `{e:?}`: one kind
    /// (`BadEncoding`) carries the stored bytes themselves.
    fn from(e: keyring_core::Error) -> Self {
        use keyring_core::Error as E;
        StoreError(match e {
            E::NoStorageAccess(why) => format!("{LOCKED}: {why}"),
            E::PlatformFailure(why) => format!("the password store failed: {why}"),
            E::NoEntry => "no saved password".to_string(),
            E::BadEncoding(_) | E::BadDataFormat(..) => {
                "the saved password could not be read".to_string()
            }
            E::NoDefaultStore => "there is no password store".to_string(),
            E::TooLong(what, limit) => format!("{what} is longer than the store allows ({limit})"),
            _ => "the password store refused the request".to_string(),
        })
    }
}

/// Somewhere a password can be kept for a player.
pub trait PasswordStore: Send + Sync {
    /// Keeps `password` for `account`, replacing any already kept.
    fn save(&self, account: &str, password: &str) -> Result<(), StoreError>;
    /// The password kept for `account`, or `None` when there is none.
    fn load(&self, account: &str) -> Result<Option<String>, StoreError>;
    /// Removes any password kept for `account`. Removing one that is not there is
    /// not an error.
    fn forget(&self, account: &str) -> Result<(), StoreError>;
    /// The names of every entry kept under [`SERVICE`]: entry names only,
    /// never a password. Older builds' entries ([`zone_entry_name`]) are
    /// among them, so they can be adopted ([`adopt_zone_entries`]).
    fn accounts(&self) -> Result<Vec<String>, StoreError>;
}

/// What [`adopt_zone_entries`] did, in counts of names: never a name or a
/// password, so it can be logged as it is.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Adopted {
    /// Names whose older entries all held one password, now the name's entry.
    pub adopted: usize,
    /// Names that already had an entry of their own: the older ones go.
    pub superseded: usize,
    /// Names whose older entries held different passwords: none adopted, and
    /// they stay until the name has an entry of its own.
    pub differing: usize,
    /// Names the store would not read, save or delete for: left as they
    /// were, for the next start.
    pub failed: usize,
}

/// Adopts the entries older builds kept for each name in each zone,
/// `name@host:port`, into one entry for the name ([`account`]).
///
/// A name's older entries are adopted only when every one of them holds the
/// same password: the name's entry is saved first, then the older ones are
/// deleted, so a start cut short adopts again next time. When they differ,
/// none is adopted, and the player types the password once. A name that
/// already has an entry of its own keeps it: never overwritten, its older
/// entries are deleted. Nothing here reads a password except to compare and
/// save it, and nothing is logged but counts.
pub fn adopt_zone_entries(store: &dyn PasswordStore) -> Result<Adopted, StoreError> {
    let all = store.accounts()?;
    let own: BTreeSet<&str> = all
        .iter()
        .filter(|e| zone_entry_name(e).is_none())
        .map(String::as_str)
        .collect();
    // Grouped by the name as the store keeps it now, so `Pilot@...` and
    // `pilot@...` are one name, whose passwords must agree.
    let mut older: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for e in &all {
        if let Some(key) = zone_entry_name(e).and_then(account) {
            older.entry(key).or_default().push(e);
        }
    }
    let mut done = Adopted::default();
    for (key, entries) in older {
        if !own.contains(key.as_str()) {
            match one_password(store, &entries) {
                Err(()) => {
                    done.failed += 1;
                    continue;
                }
                Ok(Same::Differ) => {
                    done.differing += 1;
                    continue;
                }
                Ok(Same::One(password)) => {
                    if store.save(&key, &password).is_err() {
                        done.failed += 1;
                        continue;
                    }
                    done.adopted += 1;
                }
                Ok(Same::None) => {}
            }
        } else {
            done.superseded += 1;
        }
        // Every one is tried, even after one fails.
        let forgot = entries.iter().map(|e| store.forget(e)).collect::<Vec<_>>();
        if forgot.iter().any(Result::is_err) {
            done.failed += 1;
        }
    }
    Ok(done)
}

enum Same {
    /// Every entry holds this password.
    One(String),
    /// They do not all hold the same one.
    Differ,
    /// None holds any: they went while being read.
    None,
}

fn one_password(store: &dyn PasswordStore, entries: &[&str]) -> Result<Same, ()> {
    let mut first: Option<String> = None;
    for e in entries {
        match store.load(e) {
            Ok(Some(p)) => match &first {
                None => first = Some(p),
                Some(f) if *f == p => {}
                Some(_) => return Ok(Same::Differ),
            },
            Ok(None) => {}
            Err(_) => return Err(()),
        }
    }
    Ok(first.map_or(Same::None, Same::One))
}

/// Deletes the saved password for a name, `account` ([`account`]), and any
/// entries an older build kept for that name in each zone, so that a later
/// start cannot adopt one of them back ([`adopt_zone_entries`]). The name's
/// own entry goes first; if it cannot, nothing else is tried. A store that
/// will not list its entries is a failed delete too: the older entries it
/// could not find may still be there for a later start to adopt.
pub fn forget_name(store: &dyn PasswordStore, account: &str) -> Result<(), StoreError> {
    store.forget(account)?;
    let all = store.accounts()?;
    let mut failed = None;
    for e in all {
        if zone_entry_name(&e).and_then(self::account).as_deref() == Some(account)
            && let Err(e) = store.forget(&e)
        {
            failed = Some(e);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Deletes the entries an older build kept for `account` ([`account`]) in
/// each zone that hold a password `refused` says a zone has just refused as
/// wrong, so that a later start cannot adopt it back
/// ([`adopt_zone_entries`]). Entries holding anything else are left. An entry
/// that cannot be read stops it, as an error.
pub fn forget_older_holding(
    store: &dyn PasswordStore,
    account: &str,
    refused: &dyn Fn(&str) -> bool,
) -> Result<(), StoreError> {
    let mut failed = None;
    for e in store.accounts()? {
        if zone_entry_name(&e).and_then(self::account).as_deref() != Some(account) {
            continue;
        }
        if store.load(&e)?.is_some_and(|p| refused(&p))
            && let Err(x) = store.forget(&e)
        {
            failed = Some(x);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// The operating system's own vault.
pub struct OsStore {
    store: Arc<keyring_core::CredentialStore>,
}

impl fmt::Debug for OsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OsStore")
    }
}

impl OsStore {
    /// Opens this machine's vault, or `Ok(None)` when it has none -- which is
    /// when the client draws no tickbox at all.
    ///
    /// On Linux this can block while the desktop's keyring is asked whether it
    /// is there, so the client calls it away from the thread that draws. It
    /// first checks, without asking anyone, whether there is a session message
    /// bus to ask on: with none, there is certainly no vault.
    pub fn open() -> Result<Option<Self>, StoreError> {
        if !could_have_a_vault() {
            return Ok(None);
        }
        match open_platform_store() {
            Ok(Some(store)) => Ok(Some(Self { store })),
            Ok(None) => Ok(None),
            // A locked vault is still a vault: the tickbox stays, and the
            // vault asks the player when it is used.
            Err(e) if matches!(e, keyring_core::Error::NoStorageAccess(_)) => Err(e.into()),
            // Anything else at start-up means there is nothing usable here.
            Err(e) => {
                log::info!("no password store: {}", StoreError::from(e));
                Ok(None)
            }
        }
    }

    fn entry(&self, account: &str) -> Result<keyring_core::Entry, StoreError> {
        Ok(self.store.build(SERVICE, account, None)?)
    }
}

impl PasswordStore for OsStore {
    fn save(&self, account: &str, password: &str) -> Result<(), StoreError> {
        self.entry(account)?.set_password(password)?;
        Ok(())
    }

    fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
        match self.entry(account)?.get_password() {
            Ok(p) => Ok(Some(p)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn forget(&self, account: &str) -> Result<(), StoreError> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn accounts(&self) -> Result<Vec<String>, StoreError> {
        let (key, value) = SEARCH;
        let spec = HashMap::from([(key, value)]);
        Ok(self
            .store
            .search(&spec)?
            .iter()
            .filter_map(|e| e.get_specifiers())
            .filter(|(service, _)| service == SERVICE)
            .map(|(_, account)| account)
            .collect())
    }
}

/// How this machine's vault is asked for every entry under [`SERVICE`].
/// Windows matches a pattern against `account.service`; the Keychain and
/// the Secret Service match the service itself.
#[cfg(target_os = "windows")]
const SEARCH: (&str, &str) = ("pattern", r"\.Open SubSpace$");
#[cfg(not(target_os = "windows"))]
const SEARCH: (&str, &str) = ("service", SERVICE);

#[cfg(target_os = "windows")]
fn open_platform_store() -> keyring_core::Result<Option<Arc<keyring_core::CredentialStore>>> {
    Ok(Some(windows_native_keyring_store::Store::new()?))
}

#[cfg(target_os = "macos")]
fn open_platform_store() -> keyring_core::Result<Option<Arc<keyring_core::CredentialStore>>> {
    Ok(Some(apple_native_keyring_store::keychain::Store::new()?))
}

#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
fn open_platform_store() -> keyring_core::Result<Option<Arc<keyring_core::CredentialStore>>> {
    Ok(Some(zbus_secret_service_keyring_store::Store::new()?))
}

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(
        unix,
        not(any(target_os = "macos", target_os = "ios", target_os = "android"))
    )
)))]
fn open_platform_store() -> keyring_core::Result<Option<Arc<keyring_core::CredentialStore>>> {
    Ok(None)
}

/// Whether this machine could have a vault at all, answered without asking one.
///
/// Only Linux and the other Unixes can say no here: their vault is reached over
/// the session's message bus, and with no bus there is nothing to reach. Both
/// places the bus is announced are checked -- the environment variable, and the
/// socket in the user's runtime folder -- before deciding there is none.
fn could_have_a_vault() -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        return true;
    }
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| own_uid().map(|uid| format!("/run/user/{uid}").into()));
    runtime.is_some_and(|dir| dir.join("bus").exists())
}

/// This process's user number, read from `/proc` rather than through a system
/// call, which would need code this crate does not allow.
fn own_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Opens a vault: the vault, `None` when there is none, or why it would not open.
type Opener = dyn Fn() -> Result<Option<Arc<dyn PasswordStore>>, StoreError> + Send + Sync;

/// A vault that would not open when the client started because it was locked,
/// or the player said no to its prompt. It is still a vault, so the client
/// offers the tickbox, and it is opened when first used -- the vault asks the
/// player then -- and again at each use until it opens. Each use while it will
/// not open fails as a locked vault does.
pub struct OpensWhenUsed {
    open: Box<Opener>,
    opened: Mutex<Option<Arc<dyn PasswordStore>>>,
}

impl fmt::Debug for OpensWhenUsed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OpensWhenUsed")
    }
}

impl OpensWhenUsed {
    /// A vault that `open` opens.
    pub fn new(
        open: impl Fn() -> Result<Option<Arc<dyn PasswordStore>>, StoreError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            open: Box::new(open),
            opened: Mutex::new(None),
        }
    }

    /// This machine's vault, opened at first use ([`OsStore::open`]).
    pub fn os() -> Self {
        Self::new(|| Ok(OsStore::open()?.map(|s| Arc::new(s) as Arc<dyn PasswordStore>)))
    }

    fn store(&self) -> Result<Arc<dyn PasswordStore>, StoreError> {
        let mut opened = self
            .opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = opened.as_ref() {
            return Ok(Arc::clone(store));
        }
        let store =
            (self.open)()?.ok_or_else(|| StoreError("there is no password store".to_string()))?;
        *opened = Some(Arc::clone(&store));
        Ok(store)
    }
}

impl PasswordStore for OpensWhenUsed {
    fn save(&self, account: &str, password: &str) -> Result<(), StoreError> {
        self.store()?.save(account, password)
    }

    fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
        self.store()?.load(account)
    }

    fn forget(&self, account: &str) -> Result<(), StoreError> {
        self.store()?.forget(account)
    }

    fn accounts(&self) -> Result<Vec<String>, StoreError> {
        self.store()?.accounts()
    }
}

/// A store that keeps passwords in memory, for tests. It can be told to behave
/// as a locked vault.
#[derive(Default)]
pub struct MemoryStore {
    kept: Mutex<HashMap<String, String>>,
    locked: Mutex<bool>,
}

impl fmt::Debug for MemoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let accounts: Vec<String> = self
            .kept
            .lock()
            .map(|k| k.keys().cloned().collect())
            .unwrap_or_default();
        f.debug_struct("MemoryStore")
            .field("accounts", &accounts)
            .finish_non_exhaustive()
    }
}

impl MemoryStore {
    /// Every call fails as a locked vault does, until unlocked.
    pub fn lock(&self, locked: bool) {
        if let Ok(mut l) = self.locked.lock() {
            *l = locked;
        }
    }

    fn check(&self) -> Result<(), StoreError> {
        if self.locked.lock().is_ok_and(|l| *l) {
            return Err(StoreError(LOCKED.to_string()));
        }
        Ok(())
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl PasswordStore for MemoryStore {
    fn save(&self, account: &str, password: &str) -> Result<(), StoreError> {
        self.check()?;
        self.kept()
            .insert(account.to_string(), password.to_string());
        Ok(())
    }

    fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
        self.check()?;
        Ok(self.kept().get(account).cloned())
    }

    fn forget(&self, account: &str) -> Result<(), StoreError> {
        self.check()?;
        self.kept().remove(account);
        Ok(())
    }

    fn accounts(&self) -> Result<Vec<String>, StoreError> {
        self.check()?;
        let mut all: Vec<String> = self.kept().keys().cloned().collect();
        all.sort();
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "hunter2-correct-horse";

    /// One entry for each name, whatever the zone, and never one that could
    /// be taken for an older build's entry for a name in a zone.
    #[test]
    fn the_entry_name_is_the_name_alone() {
        assert_eq!(account(" Pilot One ").as_deref(), Some("pilot one"));
        assert_eq!(account("PILOT"), account("pilot"));
        assert_eq!(account("  "), None);
        assert_eq!(account("x@zone:1"), None, "a `:` is no name");
        assert_eq!(account("a@b").as_deref(), Some("a@b"));

        assert_eq!(
            zone_entry_name("pilot one@zone.example:5000"),
            Some("pilot one")
        );
        assert_eq!(zone_entry_name("a@b@z:1"), Some("a@b"));
        for own in ["pilot", "a@b", "a@b.example"] {
            assert_eq!(zone_entry_name(own), None, "{own}");
        }
    }

    #[test]
    fn save_load_forget() {
        let s = MemoryStore::default();
        assert_eq!(s.load("a@z:1"), Ok(None));
        s.save("a@z:1", SECRET).expect("saved");
        assert_eq!(s.load("a@z:1").expect("read").as_deref(), Some(SECRET));
        s.forget("a@z:1").expect("forgot");
        s.forget("a@z:1").expect("forgetting twice is fine");
        assert_eq!(s.load("a@z:1"), Ok(None));
        s.lock(true);
        assert!(s.load("a@z:1").expect_err("locked").is_locked());
    }

    fn kept(s: &MemoryStore) -> Vec<(String, String)> {
        let mut all: Vec<(String, String)> = s
            .accounts()
            .expect("listed")
            .into_iter()
            .map(|a| {
                let p = s.load(&a).expect("read").expect("there");
                (a, p)
            })
            .collect();
        all.sort();
        all
    }

    fn store(entries: &[(&str, &str)]) -> MemoryStore {
        let s = MemoryStore::default();
        for (a, p) in entries {
            s.save(a, p).expect("saved");
        }
        s
    }

    /// A name whose older entries all hold one password gets it as its own
    /// entry, and the older ones go. Where they differ, none is adopted and
    /// they stay. A name with an entry of its own keeps it, never
    /// overwritten, and its older entries go. Other names are left alone.
    #[test]
    fn older_entries_are_adopted_only_when_they_agree() {
        let s = store(&[
            ("same@a.example:1", "Invented1"),
            ("same@b.example:2", "Invented1"),
            ("differ@a.example:1", "InventedX"),
            ("differ@b.example:2", "InventedY"),
            ("owned@a.example:1", "OldInvented"),
            ("owned", "NewInvented"),
            ("alone", "Invented3"),
        ]);
        let done = adopt_zone_entries(&s).expect("adopted");
        assert_eq!(
            done,
            Adopted {
                adopted: 1,
                superseded: 1,
                differing: 1,
                failed: 0
            }
        );
        let want: Vec<(String, String)> = [
            ("alone", "Invented3"),
            ("differ@a.example:1", "InventedX"),
            ("differ@b.example:2", "InventedY"),
            ("owned", "NewInvented"),
            ("same", "Invented1"),
        ]
        .iter()
        .map(|(a, p)| (a.to_string(), p.to_string()))
        .collect();
        assert_eq!(kept(&s), want);
        assert_eq!(
            adopt_zone_entries(&s).expect("again"),
            Adopted {
                differing: 1,
                ..Adopted::default()
            },
            "a second start finds only the ones that differ"
        );
        assert_eq!(kept(&s), want);
    }

    /// Older entries are one name however the name was written in them:
    /// `Pilot`, ` pilot` and `pilot` holding different passwords differ, and
    /// none is adopted; holding one, it is.
    #[test]
    fn older_entries_are_one_name_however_it_was_written() {
        let s = store(&[
            ("Pilot@a.example:1", "Invented1"),
            ("pilot@b.example:2", "Invented2"),
            ("Ace@a.example:1", "Invented3"),
            (" ace@b.example:2", "Invented3"),
        ]);
        let done = adopt_zone_entries(&s).expect("adopted");
        assert_eq!((done.adopted, done.differing), (1, 1));
        assert_eq!(s.load("pilot").expect("read"), None);
        assert_eq!(s.load("ace").expect("read").as_deref(), Some("Invented3"));
        assert_eq!(s.load("Ace@a.example:1").expect("read"), None);
    }

    /// A store that will not be read adopts nothing and deletes nothing.
    #[test]
    fn a_locked_store_adopts_nothing() {
        let s = store(&[("same@a.example:1", "Invented1")]);
        s.lock(true);
        assert!(adopt_zone_entries(&s).expect_err("locked").is_locked());
        s.lock(false);
        assert_eq!(
            kept(&s),
            vec![("same@a.example:1".to_string(), "Invented1".to_string())]
        );
    }

    /// Deleting a name's password takes its older entries with it, so a
    /// later start cannot adopt a password the player or a zone has just
    /// thrown out; other names' entries stay.
    #[test]
    fn forgetting_a_name_takes_its_older_entries_too() {
        let s = store(&[
            ("pilot", "Invented1"),
            ("pilot@a.example:1", "Invented1"),
            ("pilot@b.example:2", "Invented2"),
            ("other@a.example:1", "Invented3"),
        ]);
        forget_name(&s, "pilot").expect("forgot");
        assert_eq!(
            kept(&s),
            vec![("other@a.example:1".to_string(), "Invented3".to_string())]
        );
    }

    /// A store that deletes but will not list.
    struct WillNotList(MemoryStore);

    impl PasswordStore for WillNotList {
        fn save(&self, account: &str, password: &str) -> Result<(), StoreError> {
            self.0.save(account, password)
        }
        fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
            self.0.load(account)
        }
        fn forget(&self, account: &str) -> Result<(), StoreError> {
            self.0.forget(account)
        }
        fn accounts(&self) -> Result<Vec<String>, StoreError> {
            let locked = MemoryStore::default();
            locked.lock(true);
            locked.accounts()
        }
    }

    /// Deleting a name in a store that will not list cannot find its older
    /// entries, which a later start could adopt: that is a failed delete.
    #[test]
    fn a_deletion_that_cannot_list_has_failed() {
        let s = WillNotList(store(&[
            ("pilot", "Invented1"),
            ("pilot@a.example:1", "Invented1"),
        ]));
        assert!(forget_name(&s, "pilot").is_err());
        assert_eq!(s.0.load("pilot").expect("read"), None, "its own went");
    }

    /// After a refusal as wrong, the older entries for that name holding the
    /// refused password go; those holding another, and another name's, stay.
    #[test]
    fn older_entries_holding_a_refused_password_go() {
        let s = store(&[
            ("pilot", "Invented2"),
            ("pilot@a.example:1", "Invented1"),
            ("pilot@b.example:2", "Invented1"),
            ("pilot@c.example:3", "Invented2"),
            ("other@a.example:1", "Invented1"),
        ]);
        forget_older_holding(&s, "pilot", &|p| p == "Invented1").expect("done");
        assert_eq!(
            kept(&s),
            vec![
                ("other@a.example:1".to_string(), "Invented1".to_string()),
                ("pilot".to_string(), "Invented2".to_string()),
                ("pilot@c.example:3".to_string(), "Invented2".to_string()),
            ]
        );
        let locked = store(&[("pilot@a.example:1", "Invented1")]);
        locked.lock(true);
        assert!(forget_older_holding(&locked, "pilot", &|_| true).is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn the_windows_search_names_the_service() {
        assert_eq!(SEARCH.0, "pattern");
        assert!(
            SEARCH.1.ends_with(&format!(r"\.{SERVICE}$")),
            "{}",
            SEARCH.1
        );
    }

    /// A vault locked at start is opened when first used, and at each use
    /// until it opens: each use it stays locked fails as a locked vault does,
    /// and once open it is not opened again.
    #[test]
    fn a_vault_locked_at_start_opens_when_used() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let inner = Arc::new(MemoryStore::default());
        let tries = Arc::new(AtomicUsize::new(0));
        let store = {
            let (inner, tries) = (Arc::clone(&inner), Arc::clone(&tries));
            OpensWhenUsed::new(move || {
                // Locked for the first two tries, as if the player said no.
                if tries.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(StoreError(LOCKED.to_string()))
                } else {
                    Ok(Some(Arc::clone(&inner) as Arc<dyn PasswordStore>))
                }
            })
        };
        assert!(store.save("a@z:1", SECRET).expect_err("locked").is_locked());
        assert!(store.load("a@z:1").expect_err("locked").is_locked());
        store.save("a@z:1", SECRET).expect("opened and saved");
        assert_eq!(store.load("a@z:1").expect("read").as_deref(), Some(SECRET));
        store.forget("a@z:1").expect("forgot");
        assert_eq!(inner.load("a@z:1"), Ok(None));
        assert_eq!(tries.load(Ordering::SeqCst), 3, "opened once");
        // One that turns out to be no vault at all says so, and is not locked.
        let none = OpensWhenUsed::new(|| Ok(None));
        assert!(!none.load("a@z:1").expect_err("none").is_locked());
        assert!(!format!("{:?}", OpensWhenUsed::new(|| Ok(None))).is_empty());
    }

    /// Nothing here prints the password: not the stores, and not the error made
    /// from a failure that carries the stored bytes themselves.
    #[test]
    fn nothing_here_can_print_the_password() {
        let s = MemoryStore::default();
        s.save("pilot@zone:1", SECRET).expect("saved");
        let shown = format!("{s:?}");
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(
            shown.contains("pilot@zone:1"),
            "the account still shows: {shown}"
        );

        let e: StoreError = keyring_core::Error::BadEncoding(SECRET.as_bytes().to_vec()).into();
        for text in [format!("{e}"), format!("{e:?}")] {
            assert!(!text.contains(SECRET), "{text}");
            assert!(!text.contains("104"), "not even as bytes: {text}");
        }
    }

    /// The real vault, on the machine running the test: save, read back and
    /// delete a throwaway entry.
    ///
    /// Ignored by default because it writes to the vault of whoever runs it --
    /// on a developer's own machine, their own Credential Manager or Keychain.
    /// Run it with `cargo test -p oss-credstore -- --ignored` on a machine
    /// where that is wanted, such as a CI runner.
    #[test]
    #[ignore = "writes a throwaway entry to this machine's real password store"]
    fn the_real_vault_round_trips_a_throwaway_entry() {
        let Some(store) = OsStore::open().expect("vault opens") else {
            eprintln!("no password store on this machine; nothing to test");
            return;
        };
        let who = account("oss-credstore-selftest").expect("a name");
        store.save(&who, SECRET).expect("saved");
        assert_eq!(store.load(&who).expect("read").as_deref(), Some(SECRET));
        store.forget(&who).expect("deleted");
        assert_eq!(store.load(&who).expect("read"), None);
    }
}
