//! The login across the automatic encryption order: whatever rungs are tried
//! and left, the name and password go out once, under the rung the connection
//! ends on, and an answer from a rung already left is not taken.
//!
//! No zone answers here: what the session puts on the wire is what a zone
//! would get, so the logins are counted as they leave.

use std::collections::BTreeSet;

use oss_net::{Era, Handshake, Ladder, LadderProgress, MechanismId, NullCipher, Step};
use oss_session::security::{MechanismInUse, Negotiation};
use oss_session::{Session, SessionConfig, SessionEvent};

const NAME: &str = "LadderProbe";
const PASSWORD: &str = "Invented-Marker9";
/// How long a rung may go unanswered, as the client's own order has it.
const STEP_AFTER_MS: u64 = oss_session::security::FALLBACK_AFTER_MS;

/// A rung that sends a marked hello every poll, and is established by the
/// datagram `[0xEE, 0x02, id]` -- its answer -- if one comes.
struct Rung {
    id: u8,
    answered: bool,
}

impl Rung {
    fn new(id: u8) -> Box<Self> {
        Box::new(Self {
            id,
            answered: false,
        })
    }
}

impl Handshake for Rung {
    fn on_datagram(&mut self, _: u64, data: &[u8], _: &mut Vec<Vec<u8>>) -> Step {
        if data == [0xEE, 0x02, self.id] {
            self.answered = true;
            Step::Established(Box::new(NullCipher))
        } else {
            Step::Pending
        }
    }

    fn poll(&mut self, _: u64, out: &mut Vec<Vec<u8>>) -> Step {
        out.push(vec![0, 1, 0xEE, self.id]);
        Step::Pending
    }

    fn answered(&self) -> bool {
        self.answered
    }
}

/// The last rung: established on its first poll, as a zone that answers at
/// once would have it.
struct AtOnce;

impl Handshake for AtOnce {
    fn on_datagram(&mut self, _: u64, _: &[u8], _: &mut Vec<Vec<u8>>) -> Step {
        Step::Pending
    }

    fn poll(&mut self, _: u64, _: &mut Vec<Vec<u8>>) -> Step {
        Step::Established(Box::new(NullCipher))
    }
}

fn id(name: &str) -> MechanismId {
    MechanismId::new(name).expect("a mechanism name")
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// What left the session, and when.
struct Wire {
    /// (time, local port, datagram)
    sent: Vec<(u64, u16, Vec<u8>)>,
    connected_at: Option<u64>,
    port: u16,
    progress: LadderProgress,
}

impl Wire {
    /// Logins: the datagrams carrying the password.
    fn logins(&self) -> Vec<&(u64, u16, Vec<u8>)> {
        self.sent
            .iter()
            .filter(|(_, _, d)| has(d, PASSWORD.as_bytes()))
            .collect()
    }

    /// The logins that left, told apart by their reliable sequence number: a
    /// resend -- alone, or in a cluster with other packets the first time --
    /// is the same login. The login's kind byte and flags come just before
    /// the name, and the reliable header (`00 03`, then the number) just
    /// before those.
    fn distinct_logins(&self) -> BTreeSet<u32> {
        self.logins()
            .iter()
            .map(|(_, _, d)| {
                let at = d
                    .windows(NAME.len())
                    .position(|w| w == NAME.as_bytes())
                    .expect("the name");
                assert_eq!(d[at - 8..at - 6], [0, 3], "a reliable packet: {d:02x?}");
                u32::from_le_bytes(d[at - 6..at - 2].try_into().expect("four bytes"))
            })
            .collect()
    }
}

/// Runs a session over a ladder of two answerable rungs and one that
/// establishes at once, for `ms`, handing it `answers` at their times.
fn run(answers: &[(u64, Vec<u8>)], ms: u64) -> Wire {
    let ladder = Ladder::new(
        STEP_AFTER_MS,
        vec![
            (
                id("first@example.org"),
                Era::Modern,
                Rung::new(1) as Box<dyn Handshake>,
            ),
            (id("second@example.org"), Era::SubSpace, Rung::new(2)),
            (id("last@example.org"), Era::SubSpace, Box::new(AtOnce)),
        ],
    )
    .expect("a ladder");
    let progress = ladder.progress();
    let cfg = SessionConfig {
        name: NAME.into(),
        password: PASSWORD.into(),
        ..Default::default()
    };
    let mut s = Session::with_negotiation(
        cfg,
        0,
        Negotiation {
            handshake: Box::new(ladder),
            mechanism: MechanismInUse::Automatic(progress.clone()),
        },
    );
    let mut wire = Wire {
        sent: Vec::new(),
        connected_at: None,
        port: 1000,
        progress,
    };
    s.set_local_endpoint(0x7F00_0001, wire.port);
    for now in (0..ms).step_by(10) {
        for (_, d) in answers.iter().filter(|(at, _)| *at == now) {
            s.handle_datagram(now, d);
        }
        s.tick(now);
        while let Some(d) = s.poll_transmit() {
            wire.sent.push((now, wire.port, d));
        }
        if s.take_fresh_endpoint() {
            wire.port += 1;
            s.set_local_endpoint(0x7F00_0001, wire.port);
        }
        while let Some(ev) = s.poll_event() {
            if matches!(ev, SessionEvent::Connected) && wire.connected_at.is_none() {
                wire.connected_at = Some(now);
            }
        }
    }
    wire
}

/// Two rungs that never answer, then one that does: before it, only the
/// rungs' own hellos leave, none with the name or password. Then one login,
/// resent until acknowledged, all from the last rung's port.
#[test]
fn one_login_leaves_and_only_under_the_last_rung() {
    let wire = run(&[], 10_000);
    let connected = wire.connected_at.expect("the last rung connects");
    assert!(connected >= 2 * STEP_AFTER_MS, "both rungs were waited for");
    assert_eq!(
        wire.progress.established().map(MechanismId::as_str),
        Some("last@example.org")
    );
    let before: Vec<_> = wire
        .sent
        .iter()
        .filter(|(t, _, _)| *t < connected)
        .collect();
    assert!(!before.is_empty());
    for (_, _, d) in &before {
        assert!(d.len() == 4 && d[..3] == [0, 1, 0xEE], "a hello: {d:02x?}");
        assert!(!has(d, PASSWORD.as_bytes()) && !has(d, NAME.as_bytes()));
    }
    let logins = wire.logins();
    assert!(!logins.is_empty(), "a login left");
    assert_eq!(
        wire.distinct_logins().len(),
        1,
        "one login, resent until acknowledged"
    );
    assert!(
        logins.iter().all(|(_, p, _)| *p == wire.port),
        "from the last port"
    );
}

/// The first rung's answer, in time: the connection stays on it and the
/// login goes out once under it, no other rung tried.
#[test]
fn an_answer_in_time_keeps_its_rung() {
    let wire = run(&[(1_200, vec![0xEE, 0x02, 1])], 10_000);
    assert_eq!(wire.connected_at, Some(1_200));
    assert_eq!(
        wire.progress.established().map(MechanismId::as_str),
        Some("first@example.org")
    );
    assert!(
        !wire.sent.iter().any(|(_, _, d)| d.len() == 4 && d[3] == 2),
        "the second rung was never tried"
    );
    assert_eq!(wire.distinct_logins().len(), 1, "one login");
}

/// The first rung's answer, late: the ladder has moved on, and the answer is
/// not taken by the rung in use. The connection is made by the rung the ladder
/// is on, and one login leaves, under it.
#[test]
fn a_late_answer_from_a_rung_left_behind_is_not_taken() {
    let late = STEP_AFTER_MS + 200;
    let wire = run(&[(late, vec![0xEE, 0x02, 1])], 10_000);
    let connected = wire.connected_at.expect("connects");
    assert!(connected >= 2 * STEP_AFTER_MS, "not on the late answer");
    assert_eq!(
        wire.progress.established().map(MechanismId::as_str),
        Some("last@example.org")
    );
    let logins = wire.logins();
    assert!(
        logins
            .iter()
            .all(|(t, p, _)| *t >= connected && *p == wire.port)
    );
    assert_eq!(wire.distinct_logins().len(), 1, "one login");
}

/// A zone answered OpenSec earlier in the run, so the client's automatic
/// order is kept to it, and now the zone never answers at all. OpenSec is not
/// left on the clock, so the order's later rungs are never tried and no login
/// goes anywhere; and the connection still ends, at OpenSec's own limit,
/// rather than waiting on. The ladder is built as the client builds it.
#[test]
fn a_kept_rung_to_a_zone_that_never_answers_ends_with_no_login() {
    use oss_session::security::{ClientContext, MechanismRegistry, SecurityMode, client_handshake};
    let registry = MechanismRegistry::builtin();
    let rungs: Vec<String> =
        match client_handshake(&registry, &SecurityMode::Auto, &ClientContext::new(7))
            .expect("the automatic order")
            .mechanism
        {
            MechanismInUse::Automatic(p) => p.rungs().map(|m| m.as_str().to_owned()).collect(),
            other => panic!("a ladder, not {other:?}"),
        };
    assert!(rungs.len() > 1, "an order to step down: {rungs:?}");
    assert_eq!(rungs[0], "opensec", "{rungs:?}");
    let ctx = ClientContext::new(7).answered_before(id("opensec"));
    let negotiation =
        client_handshake(&registry, &SecurityMode::Auto, &ctx).expect("the automatic order");
    let MechanismInUse::Automatic(progress) = negotiation.mechanism.clone() else {
        panic!("a ladder");
    };
    let cfg = SessionConfig {
        name: NAME.into(),
        password: PASSWORD.into(),
        ..Default::default()
    };
    let mut s = Session::with_negotiation(cfg, 0, negotiation);
    s.set_local_endpoint(0x7F00_0001, 1000);
    // Well past every limit a rung or the connection has.
    const WATCH_MS: u64 = 120_000;
    let mut sent = Vec::new();
    let mut closed_at = None;
    let mut connected = false;
    for now in (0..WATCH_MS).step_by(10) {
        s.tick(now);
        while let Some(d) = s.poll_transmit() {
            sent.push(d);
        }
        assert_eq!(progress.current().as_str(), "opensec", "at {now} ms");
        while let Some(ev) = s.poll_event() {
            match ev {
                SessionEvent::Connected => connected = true,
                SessionEvent::Closed(_) if closed_at.is_none() => closed_at = Some(now),
                _ => {}
            }
        }
        if closed_at.is_some() {
            break;
        }
    }
    let closed_at = closed_at.expect("the connection ends");
    // Kept: it outlasted the time a rung is given before the next is tried,
    // and ended at OpenSec's own limit for an answer.
    assert!(
        (10_000..=11_000).contains(&closed_at),
        "ended at {closed_at} ms"
    );
    assert!(closed_at > STEP_AFTER_MS);
    assert!(!connected, "nothing connected");
    assert!(progress.established().is_none(), "no rung won");
    assert!(!sent.is_empty(), "OpenSec was tried");
    assert!(
        !sent
            .iter()
            .any(|d| has(d, PASSWORD.as_bytes()) || has(d, NAME.as_bytes())),
        "no login was sent"
    );
}
