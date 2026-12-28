//! Riding a teammate as a turret: F7, and everything that ends the ride.
//!
//! The rules are the original client's, read from nullspace (MIT) and the
//! SubSpace 1.34 client's own messages. Three of them decide the shape of this:
//!
//! - **The rider attaches at once, without waiting for the zone.** A subgame
//!   server tells everyone but the rider, so a client that waits never rides.
//! - **The rider says so whenever it lets go**, for whatever reason: a death, a
//!   change of ship or team on either side, the host leaving or shaking its
//!   turrets off. A server keeps the pair until it is told, and ignores another
//!   request for the host it still has you on.
//! - **The client checks whether you may attach.** The server checks only that
//!   the host is playing on your team, and says nothing when it refuses. A ride
//!   that turns out to be on this screen alone is let go of after 5 s.

use std::collections::VecDeque;

use oss_session::Player;
use oss_sim::fixed::ENERGY_SCALE;
use oss_sim::toggle;

use super::{Sandbox, color};

/// How long to wait for the zone's answer to attaching, in ticks: 5 s.
const ANSWER_TICKS: u32 = 500;

/// How long an answer from the zone is still taken as one, in ticks: 15 s, well
/// after giving up on it, so that an answer that late is not followed.
const ASKED_TICKS: i32 = 1500;

/// Who rides whom.
#[derive(Debug, Default)]
pub(super) struct Turrets {
    /// Each rider with its host, you included, the last to attach first: the
    /// order the original client lists them in under the host's name.
    pairs: Vec<(u16, u16)>,
    /// Attaching still has its energy to cost: it is taken once the host is
    /// shown, as nothing is reported until then.
    cost_due: bool,
    /// What you asked the zone for and it has not answered, with when.
    asked: VecDeque<(Option<u16>, u32)>,
    /// Ticks since you attached, until the zone answers or you stop waiting.
    unanswered: Option<u32>,
    /// This zone answers the player who asks, as ASSS does and subgame does not.
    zone_answers: bool,
}

impl Turrets {
    /// `rider` is now on `host`, or on nobody.
    pub(super) fn set(&mut self, rider: u16, host: Option<u16>) {
        self.pairs.retain(|(r, _)| *r != rider);
        if let Some(h) = host {
            self.pairs.insert(0, (rider, h));
        }
    }

    /// Everyone on `host` is off it.
    pub(super) fn free_riders(&mut self, host: u16) {
        self.pairs.retain(|(_, h)| *h != host);
    }

    pub(super) fn host_of(&self, rider: u16) -> Option<u16> {
        self.pairs
            .iter()
            .find(|(r, _)| *r == rider)
            .map(|(_, h)| *h)
    }

    pub(super) fn riders(&self, host: u16) -> impl Iterator<Item = u16> + '_ {
        self.pairs
            .iter()
            .filter(move |(_, h)| *h == host)
            .map(|(r, _)| *r)
    }

    /// Leaving the arena: nobody rides anyone.
    pub(super) fn clear(&mut self) {
        *self = Self {
            zone_answers: self.zone_answers,
            ..Self::default()
        };
    }

    pub(super) fn len(&self) -> usize {
        self.pairs.len()
    }

    /// Whether the zone putting you on `host` answers something you asked for,
    /// so there is nothing to follow. Anything asked before that is answered
    /// too: a server says nothing to a request that changes nothing.
    pub(super) fn answers(&mut self, host: Option<u16>, now: u32) -> bool {
        self.asked
            .retain(|(_, at)| now.wrapping_sub(*at) as i32 <= ASKED_TICKS);
        let Some(i) = self.asked.iter().position(|(h, _)| *h == host) else {
            return false;
        };
        self.asked.drain(..=i);
        self.zone_answers = true;
        true
    }
}

impl Sandbox {
    /// The turrets among the arena's players as you arrive.
    pub(super) fn read_turrets(&mut self) {
        let Some(net) = self.net.as_ref() else { return };
        let players: Vec<Player> = net.session.players().cloned().collect();
        // Only this project's server speaks OpenSec, and it answers.
        self.turrets.zone_answers |= net.session.cipher_name() == Some("opensec");
        for p in &players {
            self.listed_turret(p);
        }
    }

    /// Another player, riding already if the zone lists them so and could be
    /// right: a server not told that a ride is over goes on listing it, and its
    /// host may have left, or changed ship or team, since.
    pub(super) fn listed_turret(&mut self, p: &Player) {
        if p.pid as u16 == self.me_id {
            return;
        }
        let host = self
            .net
            .as_ref()
            .and_then(|n| n.session.player(p.attached_to))
            .filter(|h| h.ship < 8 && h.freq == p.freq && p.ship < 8 && h.pid != p.pid);
        self.turrets.set(p.pid as u16, host.map(|h| h.pid as u16));
    }

    /// The host `pid` rides.
    pub(crate) fn host_of(&self, pid: u16) -> Option<u16> {
        self.turrets.host_of(pid)
    }

    /// The ship you ride as a turret.
    pub(crate) fn my_host(&self) -> Option<u16> {
        self.turrets.host_of(self.me_id)
    }

    /// The host `pid` rides, if `pid` is drawn on it: a ship shown here, and not
    /// itself a turret.
    pub(crate) fn shown_host(&self, pid: u16) -> Option<&oss_sim::Ship> {
        let host = self.host_of(pid)?;
        let h = self.world.ship_index(host)?;
        Some(&self.world.ships[h]).filter(|h| h.is_alive() && self.host_of(host).is_none())
    }

    /// The players riding `host`, in the order they are listed under its name.
    pub(crate) fn riders(&self, host: u16) -> impl Iterator<Item = u16> + '_ {
        self.turrets.riders(host)
    }

    /// F7: lets go if you ride someone, shakes your own turrets off if you carry
    /// any, and otherwise attaches to the stat box's selected player.
    pub(super) fn toggle_attach(&mut self) {
        if self.net.is_none() || self.is_replay() || self.spectating {
            return;
        }
        if self.my_host().is_some() {
            self.let_go();
            return;
        }
        if self.riders(self.me_id).next().is_some() {
            self.shake_off_turrets();
            return;
        }
        if !self.me().is_alive() || self.balls.carrying().is_some() {
            return;
        }
        let Some(host) = self.statbox.selected().map(|p| p as u16) else {
            self.message(
                "To become a turret use PgUp/PgDn to select the host then hit F7.",
                color::YELLOW,
            );
            return;
        };
        match self.attach_refusal(host) {
            Some(why) => self.message(why, color::YELLOW),
            None => self.attach_to(host),
        }
    }

    /// Why you may not attach to `host`, in the original client's words and
    /// order.
    pub(super) fn attach_refusal(&self, host: u16) -> Option<String> {
        let session = &self.net.as_ref()?.session;
        let me = self.me();
        let settings = session.settings();
        if me.energy < me.stats.max_energy as i32 * ENERGY_SCALE {
            return Some("Not enough energy to attach.".into());
        }
        if settings
            .is_some_and(|s| me.bounty < s.ships[me.kind as usize % 8].attach_bounty() as u32)
        {
            return Some("Bounty not high enough to attach.".into());
        }
        if host == self.me_id {
            return Some("Cannot attach to self.".into());
        }
        let Some(p) = session.player(host as i16) else {
            return Some("That player has left.".into());
        };
        if p.freq as u16 != me.freq {
            return Some("Must attach to somebody of same frequency.".into());
        }
        if p.ship >= 8 {
            return Some("Cannot attach to a spectator.".into());
        }
        let limit = settings.map_or(0, |s| s.ships[p.ship as usize].turret_limit()) as usize;
        if limit == 0 {
            return Some("Target ship is not attachable.".into());
        }
        if self.riders(host).count() >= limit {
            return Some("Too many turrets already attached.".into());
        }
        if self.world.is_antiwarped(self.me_index()) {
            return Some(match self.antiwarper() {
                Some(name) => format!("AntiWarp engaged by: {name}"),
                // Your own last warp or attach is still settling.
                None => "Too soon after warping to attach.".into(),
            });
        }
        None
    }

    /// An enemy whose antiwarp reaches you, as [`oss_sim::World::is_antiwarped`]
    /// finds one.
    fn antiwarper(&self) -> Option<String> {
        let (me, range) = (self.me(), self.world.settings.anti_warp_pixels as i64);
        let at = me.pos.pixels();
        let by = self.world.ships.iter().find(|s| {
            let p = s.pos.pixels();
            let (dx, dy) = ((p.x - at.x) as i64, (p.y - at.y) as i64);
            s.is_alive()
                && s.freq != me.freq
                && s.is_on(toggle::ANTIWARP)
                && dx * dx + dy * dy <= range * range
        })?;
        Some(self.player_name(by.id as i16))
    }

    /// Attaches you to `host`, telling the zone.
    pub(super) fn attach_to(&mut self, host: u16) {
        self.ask(Some(host));
        self.ride(host);
        self.turrets.cost_due = true;
        self.turrets.unanswered = Some(0);
        // Attaching is a jump, and settles like one.
        let i = self.me_index();
        let settle = self.world.settings.anti_warp_settle_delay;
        self.world.ships[i].fake_antiwarp_end_tick = self.world.tick.wrapping_add(settle);
        if let Some(net) = self.net.as_mut() {
            net.attach = None;
        }
    }

    /// You are on `host` from now, wherever you were.
    fn ride(&mut self, host: u16) {
        self.turrets.set(self.me_id, Some(host));
        self.turrets.cost_due = false;
        self.turrets.unanswered = None;
        let name = self.player_name(host as i16);
        self.message(format!("Attached to {name}"), color::GREEN);
    }

    /// You are off your host, telling the zone, which would otherwise keep you on
    /// it and ignore you asking for it again.
    pub(super) fn let_go(&mut self) {
        if self.my_host().is_some() {
            self.turrets.set(self.me_id, None);
            self.turrets.cost_due = false;
            self.turrets.unanswered = None;
            self.ask(None);
            self.message("Detached", color::GREEN);
        }
    }

    /// The zone says you are on `host`, or on nobody. The answer to F7 changes
    /// nothing, being old news; anything else is the zone's own doing, and is
    /// followed.
    pub(super) fn zone_attached_you(&mut self, host: Option<u16>) {
        if host.is_some() && host == self.my_host() {
            self.turrets.unanswered = None;
        }
        if self.turrets.answers(host, self.world.tick) || host == self.my_host() {
            return;
        }
        match host {
            Some(h) => self.ride(h),
            None => self.let_go(),
        }
    }

    /// Shakes off the turrets riding you. Each lets go when the zone passes it on.
    pub(super) fn shake_off_turrets(&mut self) {
        if let Some(net) = self.net.as_mut() {
            net.session.detach_turrets();
            net.flush();
        }
    }

    fn ask(&mut self, host: Option<u16>) {
        if let Some(net) = self.net.as_mut() {
            net.session.attach(host.map_or(-1, |h| h as i16));
            net.flush();
            self.turrets.asked.push_back((host, self.world.tick));
        }
    }

    /// `pid` was killed, left, or changed ship or freq: it leaves its host and its
    /// turrets leave it, you included either way, as the original client does
    /// (nullspace `DetachPlayer` and `DetachAllChildren`, MIT). The server sends
    /// nothing for these, so this side has to follow on its own.
    pub(super) fn detach(&mut self, pid: u16) {
        if pid == self.me_id || self.my_host() == Some(pid) {
            self.let_go();
        }
        self.turrets.set(pid, None);
        self.turrets.free_riders(pid);
    }

    /// Riding as a turret on a host hidden for silence.
    pub(super) fn riding_hidden_host(&self) -> bool {
        self.my_host()
            .and_then(|h| self.world.ship_index(h))
            .is_some_and(|h| !self.world.ships[h].is_alive())
    }

    /// Lets go of a host the zone never put you on: it answers, and has not for
    /// 5 s; or it has shown nothing of the host in that time, whose place it
    /// sends to its turrets. Called once what has arrived is read.
    pub(super) fn give_up_unanswered(&mut self) {
        if self.turrets.unanswered.is_some_and(|t| t > ANSWER_TICKS) {
            self.message("The zone did not attach you.", color::YELLOW);
            self.let_go();
        }
    }

    /// Puts every shown turret where its host is.
    pub(super) fn ride_hosts(&mut self) {
        if let Some(ticks) = self.turrets.unanswered.as_mut() {
            *ticks += 1;
        }
        let me = self.me_id;
        for n in 0..self.turrets.len() {
            let (rider, host) = self.turrets.pairs[n];
            let at = |id| self.world.ship_index(id);
            let (Some(r), Some(h)) = (at(rider), at(host)) else {
                continue;
            };
            if !self.world.ships[r].is_alive() {
                continue;
            }
            if self.world.ships[h].is_alive() {
                self.put_on(r, h);
                // All there is to go by in a zone that does not answer.
                if rider == me && !self.turrets.zone_answers {
                    self.turrets.unanswered = None;
                }
                // What attaching costs: two thirds of your energy.
                if rider == me && std::mem::take(&mut self.turrets.cost_due) {
                    let me = &mut self.world.ships[r];
                    me.energy = (me.energy as i64 * 333 / 1000) as i32;
                }
            } else if rider == me {
                // Hidden for silence: still attached, as far as the server knows.
                // Stay where you were, not moved by the tick or your keys, until
                // it is heard from again; nothing is sent meanwhile. A host killed
                // or changing ship or freq is let go of where that is handled.
                let me = &mut self.world.ships[r];
                me.pos = me.prev_pos;
                me.vel = Default::default();
            }
        }
    }

    fn put_on(&mut self, rider: usize, host: usize) {
        let (pos, vel) = (self.world.ships[host].pos, self.world.ships[host].vel);
        let rider = &mut self.world.ships[rider];
        (rider.pos, rider.vel) = (pos, vel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The last to attach is first under the host's name; a rider is on one host
    /// at a time; and a host's riders go together, the others staying.
    #[test]
    fn riders_and_their_hosts() {
        let mut t = Turrets::default();
        for (rider, host) in [(5, 7), (6, 7), (1, 7), (8, 9)] {
            t.set(rider, Some(host));
        }
        assert_eq!(t.riders(7).collect::<Vec<_>>(), [1, 6, 5]);
        t.set(6, Some(9));
        assert_eq!(t.riders(7).collect::<Vec<_>>(), [1, 5]);
        assert_eq!((t.host_of(6), t.host_of(7)), (Some(9), None));
        t.set(5, None);
        assert_eq!(t.riders(7).collect::<Vec<_>>(), [1]);
        t.free_riders(9);
        assert_eq!((t.len(), t.host_of(1)), (1, Some(7)));
    }

    /// The zone's answers to what you asked are told from its own doing, across
    /// quick changes of mind, requests it says nothing to, and a zone that never
    /// answers.
    #[test]
    fn answers_are_told_from_the_zones_own_doing() {
        let asked = |list: &[Option<u16>], at: u32| Turrets {
            asked: list.iter().map(|h| (*h, at)).collect(),
            ..Turrets::default()
        };
        // On, off and on again before the first answer.
        let mut t = asked(&[Some(7), None, Some(7)], 100);
        for host in [Some(7), None, Some(7)] {
            assert!(t.answers(host, 120));
        }
        assert!(!t.answers(None, 121), "nothing was asked: its own doing");
        assert!(t.zone_answers);
        // The first request changed nothing, so only the second is answered.
        let mut t = asked(&[None, Some(7)], 100);
        assert!(t.answers(Some(7), 120));
        assert!(!t.answers(None, 121));
        // Another host than you asked for.
        assert!(!asked(&[Some(7)], 100).answers(Some(9), 120));
        // The clock set back since: still an answer.
        assert!(asked(&[Some(7)], 100).answers(Some(7), 50));
        // What is known of the zone outlives the arena.
        t.zone_answers = true;
        t.clear();
        assert!(t.zone_answers);
        // Never answered: forgotten, over the tick count's end too.
        let at = u32::MAX - 10;
        let later = |n: u32| at.wrapping_add(n);
        assert!(asked(&[Some(7)], at).answers(Some(7), later(ASKED_TICKS as u32)));
        assert!(!asked(&[Some(7)], at).answers(Some(7), later(ASKED_TICKS as u32 + 1)));
    }
}
