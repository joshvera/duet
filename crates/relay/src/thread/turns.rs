//! Who has the turn: the server's side of `docs/specs/thread_turn_rules.spock`.
//!
//! Every message can be late, repeated or lost, so each names what it is
//! about and is judged against what the server remembers. The names in the
//! comments are the model's rules.

use std::collections::VecDeque;

use duet_protocol::thread::{
    MemberId,
    turn::{Claim, ClaimAnswer, ClaimId, ClaimKind, Holder, LEASE_SECS, SessionId, Turn},
    wire::{ClientMessage, ServerMessage},
};
use serde::{Deserialize, Serialize};

/// Claims remembered for each member. A claim that comes back after that many
/// newer ones of its member is judged as a new one. That needs a member's own
/// machine to repeat something hundreds of prompts old.
const CLAIMS_PER_MEMBER: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Fate {
    Granted {
        turn: u64,
    },
    /// Finished, or withdrawn before it was granted.
    Over,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Remembered {
    member: MemberId,
    claim: ClaimId,
    fate: Fate,
}

/// The turn of one thread.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Turns {
    number: u64,
    since: u64,
    /// The session this turn was granted to, also after its lease expired.
    granted_to: Option<Holder>,
    /// The claim that was granted last, which alone can release the turn.
    latest: Option<(MemberId, ClaimId)>,
    /// It was released or stopped, so no renewal brings it back.
    ended: bool,
    /// Its lease ran out, and only a renewal by its session brings it back.
    lapsed: bool,
    /// When the lease runs out. Not kept across a restart: see `restarted`.
    #[serde(skip)]
    expires: u64,
    /// Oldest first.
    claims: VecDeque<Remembered>,
}

impl Turns {
    /// Read back after a restart: whoever held the turn then has a whole
    /// lease to report in. One that ran out before stays out.
    pub(crate) fn restarted(mut self, now: u64) -> Self {
        self.expires = now.saturating_add(LEASE_SECS);
        self
    }

    /// What everyone is told.
    pub(crate) fn turn(&self, now: u64) -> Turn {
        Turn {
            number: self.number,
            holder: self.holder(now),
            since: self.since,
        }
    }

    pub(crate) fn number(&self) -> u64 {
        self.number
    }

    /// Take a message about the turn, and answer it if it gets an answer.
    pub(crate) fn take(
        &mut self,
        member: MemberId,
        message: &ClientMessage,
        now: u64,
    ) -> Option<ServerMessage> {
        Some(match message {
            ClientMessage::Claim(claim) => ServerMessage::Claimed {
                claim: claim.claim,
                answer: self.claim(member, claim, now),
            },
            ClientMessage::Withdraw { claim } => ServerMessage::Claimed {
                claim: *claim,
                answer: self.withdraw(member, *claim),
            },
            ClientMessage::Release { claim, .. } => {
                self.release(member, *claim);
                return None;
            },
            ClientMessage::Renew { session, turn } => ServerMessage::Renewed {
                turn: *turn,
                held: self.renew(member, *session, *turn, now),
            },
            ClientMessage::Stop { turn } => ServerMessage::Stopped {
                turn: *turn,
                ended: self.stop(*turn, now),
            },
            ClientMessage::Hello { .. }
            | ClientMessage::Append { .. }
            | ClientMessage::Invite { .. }
            | ClientMessage::RecordOpened
            | ClientMessage::DeleteThread => return None,
        })
    }

    fn holder(&self, now: u64) -> Option<Holder> {
        self.granted_to
            .filter(|_| self.is_held() && now < self.expires)
    }

    /// Whether somebody holds the turn, as far as [`Turns::lapse`] looked.
    pub(crate) fn is_held(&self) -> bool {
        self.granted_to.is_some() && !self.ended && !self.lapsed
    }

    /// Keep it for good if the lease ran out. Whether it just did.
    pub(crate) fn lapse(&mut self, now: u64) -> bool {
        let over = self.is_held() && now >= self.expires;
        self.lapsed |= over;
        over
    }

    fn claim(&mut self, member: MemberId, claim: &Claim, now: u64) -> ClaimAnswer {
        // REMEMBER_GRANTS, REMEMBER_CLOSED, HEED_WITHDRAWN.
        match self.fate(member, claim.claim) {
            Some(Fate::Granted { turn }) => return ClaimAnswer::Granted { turn },
            Some(Fate::Over) => return ClaimAnswer::Over,
            None => {},
        }
        let me = Holder {
            member,
            session: claim.session,
        };
        let holder = self.holder(now);
        let mine = holder == Some(me);
        // CHECK_SEEN and CHECK_CONTINUED.
        if (claim.seen != self.number && !mine)
            || (claim.continues != 0 && claim.continues != self.number)
        {
            return ClaimAnswer::Moved;
        }
        // AUTO_YIELDS and SOON_YIELDS.
        let yields = claim.kind == ClaimKind::Automatic || claim.soon;
        if yields && holder.is_some() && !mine {
            return ClaimAnswer::Held;
        }
        if !mine {
            self.number += 1;
            self.since = now;
        }
        self.granted_to = Some(me);
        self.latest = Some((member, claim.claim));
        self.ended = false;
        self.lapsed = false;
        self.expires = now.saturating_add(LEASE_SECS);
        let turn = self.number;
        self.remember(member, claim.claim, Fate::Granted { turn });
        ClaimAnswer::Granted { turn }
    }

    /// Nobody waits for this claim any more. If it was granted already, the
    /// answer says so, and its adapter has a turn to finish.
    fn withdraw(&mut self, member: MemberId, claim: ClaimId) -> ClaimAnswer {
        if let Some(Fate::Granted { turn }) = self.fate(member, claim) {
            return ClaimAnswer::Granted { turn };
        }
        self.remember(member, claim, Fate::Over);
        ClaimAnswer::Over
    }

    /// RELEASE_BY_PROMPT: only the claim that was granted last ends the turn,
    /// so a late finish of an earlier prompt does not.
    fn release(&mut self, member: MemberId, claim: ClaimId) {
        self.remember(member, claim, Fate::Over);
        if self.latest == Some((member, claim)) {
            self.ended = true;
        }
    }

    /// REMEMBER_ENDED: a turn that ended is not renewed. One whose lease only
    /// ran out is, by the session that had it, if nobody claimed since.
    fn renew(&mut self, member: MemberId, session: SessionId, turn: u64, now: u64) -> bool {
        let held = turn == self.number
            && !self.ended
            && self.granted_to == Some(Holder { member, session });
        if held {
            self.lapsed = false;
            self.expires = now.saturating_add(LEASE_SECS);
        }
        held
    }

    /// End `turn` and take the next number with nobody holding it, so that
    /// this is newer than all work begun before it.
    fn stop(&mut self, turn: u64, now: u64) -> bool {
        if turn != self.number {
            return false;
        }
        self.number += 1;
        self.since = now;
        self.granted_to = None;
        self.latest = None;
        self.ended = true;
        true
    }

    /// A member who was removed holds nothing.
    pub(crate) fn drop_member(&mut self, member: MemberId) {
        self.claims.retain(|known| known.member != member);
        if self
            .granted_to
            .is_some_and(|holder| holder.member == member)
        {
            self.ended = true;
        }
    }

    fn fate(&self, member: MemberId, claim: ClaimId) -> Option<Fate> {
        self.claims
            .iter()
            .find(|known| known.member == member && known.claim == claim)
            .map(|known| known.fate)
    }

    fn remember(&mut self, member: MemberId, claim: ClaimId, fate: Fate) {
        let mine = |known: &Remembered| known.member == member;
        if let Some(known) = self
            .claims
            .iter_mut()
            .find(|known| mine(known) && known.claim == claim)
        {
            known.fate = fate;
            return;
        }
        if self.claims.iter().filter(|known| mine(known)).count() >= CLAIMS_PER_MEMBER
            && let Some(oldest) = self.claims.iter().position(mine)
        {
            self.claims.remove(oldest);
        }
        self.claims.push_back(Remembered {
            member,
            claim,
            fate,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: MemberId = MemberId(1);
    const BOB: MemberId = MemberId(2);

    fn session(member: MemberId) -> SessionId {
        SessionId([member.0 as u8; 16])
    }

    fn typed(member: MemberId, id: u8, seen: u64) -> Claim {
        Claim {
            claim: ClaimId([id; 16]),
            session: session(member),
            seen,
            continues: 0,
            kind: ClaimKind::Typed,
            soon: false,
        }
    }

    fn holder(turns: &Turns, now: u64) -> Option<MemberId> {
        turns.turn(now).holder.map(|holder| holder.member)
    }

    const fn granted(turn: u64) -> ClaimAnswer {
        ClaimAnswer::Granted { turn }
    }

    #[test]
    fn of_two_claims_at_once_the_second_has_to_ask_again() {
        let mut turns = Turns::default();
        assert_eq!(turns.claim(ALICE, &typed(ALICE, 1, 0), 0), granted(1));
        assert_eq!(turns.claim(BOB, &typed(BOB, 2, 0), 0), ClaimAnswer::Moved);
        assert_eq!(holder(&turns, 0), Some(ALICE));
        assert_eq!(turns.claim(BOB, &typed(BOB, 2, 1), 0), granted(2));
        assert_eq!(holder(&turns, 0), Some(BOB));
    }

    #[test]
    fn a_retried_claim_gets_its_first_answer_and_takes_nothing_back() {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        turns.claim(BOB, &typed(BOB, 2, 1), 0);
        // Late, and again with the turn it would need to have seen.
        for seen in [0, 2] {
            assert_eq!(turns.claim(ALICE, &typed(ALICE, 1, seen), 0), granted(1));
        }
        assert_eq!((turns.number(), holder(&turns, 0)), (2, Some(BOB)));
    }

    #[test]
    fn a_withdrawn_or_finished_claim_never_wins() {
        let mut turns = Turns::default();
        assert_eq!(turns.withdraw(ALICE, ClaimId([1; 16])), ClaimAnswer::Over);
        turns.release(ALICE, ClaimId([2; 16]));
        for id in [1, 2] {
            let answer = turns.claim(ALICE, &typed(ALICE, id, 0), 0);
            assert_eq!(answer, ClaimAnswer::Over);
        }
        assert_eq!(turns.number(), 0);
        // Another member's claim with the same id is another claim.
        assert_eq!(turns.claim(BOB, &typed(BOB, 1, 0), 0), granted(1));
        // Too late to withdraw: its adapter hears that it has the turn.
        assert_eq!(turns.withdraw(BOB, ClaimId([1; 16])), granted(1));
        assert_eq!(holder(&turns, 0), Some(BOB));
    }

    #[test]
    fn only_the_latest_prompt_of_a_turn_ends_it() {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        let mut next = typed(ALICE, 2, 1);
        next.continues = 1;
        assert_eq!(turns.claim(ALICE, &next, 0), granted(1), "the same turn");
        turns.release(ALICE, ClaimId([1; 16]));
        assert_eq!(holder(&turns, 0), Some(ALICE));
        turns.release(BOB, ClaimId([2; 16]));
        assert_eq!(holder(&turns, 0), Some(ALICE), "not its claim");
        turns.release(ALICE, ClaimId([2; 16]));
        assert_eq!(holder(&turns, 0), None);
        assert!(!turns.renew(ALICE, session(ALICE), 1, 0), "it ended");
    }

    #[test]
    fn a_message_meant_for_an_earlier_turn_takes_nothing_back() {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        turns.claim(BOB, &typed(BOB, 2, 1), 0);
        let mut late = typed(ALICE, 3, 2);
        late.continues = 1;
        assert_eq!(turns.claim(ALICE, &late, 0), ClaimAnswer::Moved);
        assert_eq!(holder(&turns, 0), Some(BOB));
    }

    #[test]
    fn automatic_and_queued_prompts_take_over_nothing() {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        let mut automatic = typed(BOB, 2, 1);
        automatic.kind = ClaimKind::Automatic;
        let mut queued = typed(BOB, 3, 1);
        queued.soon = true;
        assert_eq!(turns.claim(BOB, &automatic, 0), ClaimAnswer::Held);
        assert_eq!(turns.claim(BOB, &queued, 0), ClaimAnswer::Held);
        turns.release(ALICE, ClaimId([1; 16]));
        assert_eq!(turns.claim(BOB, &automatic, 0), granted(2), "nobody had it");
    }

    #[test]
    fn an_expired_lease_is_resumed_only_if_nobody_claimed_since() {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        assert!(turns.renew(ALICE, session(ALICE), 1, 60));
        assert_eq!(holder(&turns, 60 + LEASE_SECS - 1), Some(ALICE));
        let late = 60 + LEASE_SECS;
        assert_eq!(holder(&turns, late), None);
        assert!(!turns.renew(BOB, session(BOB), 1, late), "not Bob's turn");
        assert!(turns.renew(ALICE, session(ALICE), 1, late));
        assert_eq!(holder(&turns, late), Some(ALICE));
        // Now somebody claims while it is out.
        let later = late + LEASE_SECS;
        turns.claim(BOB, &typed(BOB, 2, 1), later);
        assert!(!turns.renew(ALICE, session(ALICE), 1, later));
        assert_eq!(holder(&turns, later), Some(BOB));
    }

    #[test]
    fn a_stop_takes_a_number_and_reaches_agents_without_a_turn() {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        let without_a_turn = Holder {
            member: BOB,
            session: session(BOB),
        };
        assert!(!turns.turn(0).ends_work_of(without_a_turn, 1));
        assert!(!turns.stop(0, 0), "the turn has moved on");
        assert!(turns.stop(1, 0));
        assert!(!turns.stop(1, 0), "a repeat stops nothing newer");
        let turn = turns.turn(0);
        assert_eq!((turn.number, turn.holder), (2, None));
        assert!(turn.ends_work_of(without_a_turn, 1));
        assert!(!turns.renew(ALICE, session(ALICE), 1, 0));
    }

    #[test]
    fn a_takeover_reaches_an_agent_that_works_without_a_turn() {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        let me = Holder {
            member: BOB,
            session: session(BOB),
        };
        let carol = MemberId(3);
        turns.claim(carol, &typed(carol, 3, 1), 0);
        assert!(turns.turn(0).ends_work_of(me, 1));
        turns.claim(BOB, &typed(BOB, 4, 2), 0);
        assert!(!turns.turn(0).ends_work_of(me, 1), "its own turn");
    }

    #[test]
    fn a_restart_keeps_the_turn_and_what_is_over() -> serde_json::Result<()> {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        turns.withdraw(BOB, ClaimId([2; 16]));
        let text = serde_json::to_string(&turns)?;
        let mut turns = serde_json::from_str::<Turns>(&text)?.restarted(1_000);
        assert_eq!(holder(&turns, 1_000), Some(ALICE));
        assert_eq!(holder(&turns, 1_000 + LEASE_SECS), None);
        let answer = turns.claim(BOB, &typed(BOB, 2, 1), 1_000);
        assert_eq!(answer, ClaimAnswer::Over);
        // And what was finished before is not renewed after.
        turns.release(ALICE, ClaimId([1; 16]));
        let text = serde_json::to_string(&turns)?;
        let mut turns = serde_json::from_str::<Turns>(&text)?.restarted(2_000);
        assert_eq!(holder(&turns, 2_000), None);
        assert!(!turns.renew(ALICE, session(ALICE), 1, 2_000));
        assert_eq!(holder(&turns, 2_000), None);
        Ok(())
    }

    #[test]
    fn a_lease_that_ran_out_stays_out_after_a_restart() -> serde_json::Result<()> {
        let mut turns = Turns::default();
        turns.claim(ALICE, &typed(ALICE, 1, 0), 0);
        assert!(!turns.lapse(LEASE_SECS - 1));
        assert!(turns.is_held());
        assert!(turns.lapse(LEASE_SECS));
        assert!(!turns.lapse(LEASE_SECS), "once");
        let text = serde_json::to_string(&turns)?;
        let mut turns = serde_json::from_str::<Turns>(&text)?.restarted(1_000);
        assert_eq!(holder(&turns, 1_000), None);
        assert!(turns.renew(ALICE, session(ALICE), 1, 1_000));
        assert_eq!(holder(&turns, 1_000), Some(ALICE));
        Ok(())
    }

    #[test]
    fn what_is_remembered_is_bounded_for_each_member() {
        let mut turns = Turns::default();
        turns.withdraw(BOB, ClaimId([0xff; 16]));
        for id in 0..CLAIMS_PER_MEMBER * 2 {
            let mut claim = [0; 16];
            claim[..8].copy_from_slice(&(id as u64).to_be_bytes());
            turns.withdraw(ALICE, ClaimId(claim));
        }
        assert_eq!(turns.claims.len(), CLAIMS_PER_MEMBER + 1);
        let bobs = turns.claim(BOB, &typed(BOB, 0xff, 0), 0);
        assert_eq!(bobs, ClaimAnswer::Over, "nobody else can push it out");
    }
}
