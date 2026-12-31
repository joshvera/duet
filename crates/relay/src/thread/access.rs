//! How a member proves who it is: it signs a challenge that names this
//! server, and is given an access token for a day.

use std::collections::HashMap;

use duet_protocol::thread::{
    Hash, MemberId, ThreadId, answers_challenge, challenge,
    wire::{AccessReply, AccessRequest, Problem, ProblemCode},
};

use super::{
    creators,
    store::{Store, problem, unauthorized},
};
use crate::token::random_hex;

/// How long a challenge can be answered, in seconds.
const CHALLENGE_SECS: u64 = 60;

/// Challenges out at once. Past it new ones are refused.
const MAX_CHALLENGES: usize = 10_000;

/// How long an access token is good for, in seconds.
const ACCESS_SECS: u64 = 86_400;

/// Access tokens of one member. Another one ends the oldest.
const TOKENS_PER_MEMBER: usize = 16;

struct Challenge {
    thread: ThreadId,
    member: MemberId,
    expires: u64,
}

struct Token {
    hash: Hash,
    expires: u64,
}

/// Kept in memory only: after a restart everyone signs again.
#[derive(Default)]
pub(crate) struct Access {
    challenges: HashMap<Hash, Challenge>,
    tokens: HashMap<(ThreadId, MemberId), Vec<Token>>,
}

impl Access {
    /// A random nonce for `member` to sign. It says nothing about whether
    /// there is such a member or thread.
    pub(crate) fn challenge(
        &mut self,
        thread: ThreadId,
        member: MemberId,
        now: u64,
    ) -> Result<Hash, Problem> {
        if self.challenges.len() >= MAX_CHALLENGES {
            self.challenges.retain(|_, known| known.expires > now);
        }
        if self.challenges.len() >= MAX_CHALLENGES {
            return Err(Problem {
                code: ProblemCode::TooFast,
                message: "the server is busy".into(),
                retry_after: Some(CHALLENGE_SECS),
            });
        }
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce)
            .map_err(|_| problem(ProblemCode::Server, "the server has no randomness"))?;
        self.challenges.insert(
            Hash(nonce),
            Challenge {
                thread,
                member,
                expires: now.saturating_add(CHALLENGE_SECS),
            },
        );
        Ok(Hash(nonce))
    }

    /// Check an answer, which uses its challenge up however it turns out. The
    /// caller has made sure that `request.server` is a name of this server.
    pub(crate) fn grant(
        &mut self,
        store: &mut Store,
        thread: ThreadId,
        request: &AccessRequest,
    ) -> Result<AccessReply, Problem> {
        let now = store.clock.now();
        let known = self
            .challenges
            .remove(&request.nonce)
            .filter(|c| c.expires > now && c.thread == thread && c.member == request.member)
            .ok_or_else(unauthorized)?;
        let loaded = store.member(thread, known.member)?;
        let key = loaded
            .state
            .signing_key(known.member)
            .ok_or_else(unauthorized)?;
        let signed = challenge(thread, known.member, &request.server, &request.nonce.0);
        let signature: &[u8; 64] = request
            .signature
            .0
            .as_slice()
            .try_into()
            .map_err(|_| unauthorized())?;
        if !answers_challenge(key, &signed, signature) {
            return Err(unauthorized());
        }
        let token = random_hex(32)
            .map_err(|_| problem(ProblemCode::Server, "the server has no randomness"))?;
        self.tokens.retain(|_, tokens| {
            tokens.retain(|token| token.expires > now);
            !tokens.is_empty()
        });
        let tokens = self.tokens.entry((thread, known.member)).or_default();
        if tokens.len() >= TOKENS_PER_MEMBER {
            tokens.remove(0);
        }
        tokens.push(Token {
            hash: creators::hash(&token),
            expires: now.saturating_add(ACCESS_SECS),
        });
        Ok(AccessReply {
            token,
            expires_in: ACCESS_SECS,
        })
    }

    /// Whose access token this is. Whether they are still a member is looked
    /// up again whenever they do anything.
    pub(crate) fn whose(&self, thread: ThreadId, token: &str, now: u64) -> Option<MemberId> {
        let given = creators::hash(token);
        let mut found = None;
        for ((of, member), tokens) in &self.tokens {
            let good = tokens.iter().fold(false, |good, token| {
                good | (token.hash.matches(&given) && token.expires > now)
            });
            if *of == thread && good {
                found = Some(*member);
            }
        }
        found
    }
}
