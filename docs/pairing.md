# Pairing and changing drivers

Status: single admission implemented. Invite identity and swaps proposed. Updated 2026-12-18.

## Summary

Run `duet pair alice -- codex` from a terminal and press Enter to
consent to recording. Without terminal stdin the command refuses before
opening a share. In a running agent, request `share { pair: "alice" }`.
The local recording question can time out. Declining, missing it or
failing to start recording leaves nothing shared and closes the approval
pane. On success the pane shows the join link, including on reconnect.

The recorded Sheprd share lasts two hours. The first connection spends
the only admission, even a viewer. The name is escaped for display and
never matched against the guest. The guest starts read-only. Confirm
their identity out of band before answering the separate auto question.

That question stays on local surfaces without a deadline. The terminal
bar and approval pane keep it open. A harness dialog that times out is
asked again, and a pane that connects later can answer too. The host
page never receives it. Yes grants auto to that guest for the rest of
the share. Keys and critical input still ask. No leaves the guest
read-only without asking again. Revoke ends the recorded share. A mode
change, kick, departure or share end withdraws the question. After a
disconnect, start a new share.

## Motivation

When Alice needs Bob's running agent, Bob wants to see her suggestions
without answering a question for each one. He still wants to answer his
agent's tool dialogs himself. When Alice can run the work locally, Bob
would rather give her the changes and watch.

Today the instructions after `take_handoff` suggest sending a link back
with `send_message` (`crates/relay/src/handoff.rs`). Guest notes go into
recordings (`crates/cli/src/host/record.rs`). A return credential needs
its own path.

## Goals and non-goals

One invite to paste. Show who can type, on which machine, and until when.
Make the return trip the same operation. Keep ordinary shares read-only
by default (`crates/cli/src/main.rs`, `crates/cli/src/mcp_server.rs`).

No account directory, remote tool approval, transfer of environment or
credentials, automatic patch application, or guarantee that only one
person edits. Agree when to stop editing.

## Proposed guide after invite identity

For swaps, both people use running agents with `duet mcp`.
Bob asks his agent for `share { pair: "alice" }`. His local pane asks

```text
Share this Codex conversation with invite alice? Sheprd, 2h, recording on
Anyone holding this invite can send ordinary prompts. Keys still ask.
```

Bob approves and sends the invite privately. Alice pastes it into her
agent's `join` tool. She sees "recording on, auto, expires 16:00".
Bob sees "invite alice, guest Alice (claude, g1), auto". Alice sends
`send_prompt { text: "Check the empty diff too" }`. Bob sees the prompt
as it goes through. If she sends Escape, he gets a question.

**Swap.** Bob pauses work and asks for
`share_handoff { guest: "g1", then: "follow" }`. He checks the recipient,
branch, files, withheld files, sizes and note, then approves locally.
Alice sees "Bob offers the task and asks to follow". She calls
`take_handoff`. Bob sees "taken, guests read-only, waiting for an offer".

Alice saves the git block outside her clean clone, runs
`duet handoff apply ../bob.handoff` there and reviews `git log` and
`git diff` before running anything. She requests
`share { follow_back: true }`. Her pane asks "Share this Claude conversation
read-only with the host of Bob's handoff? Recording on". It shows the
source, recipient fingerprint and expiry. She agrees. Bob sees the
destination and fingerprint privately and chooses **Open read-only**.
His agent sees nothing.

**Swap back.** Alice sees Bob's viewer as g1 on her share. She pauses
and calls `share_handoff { guest: "g1", then: "follow" }`, then approves.
Bob chooses **Take handoff** in the viewer, saves the block and runs
`duet handoff apply ../alice.handoff` in a clean worktree. He reviews it,
selects **Share back** for his current session and confirms. Alice opens
the new view. Neither trip restores `auto`.

## Reference

Paths below are relative to `crates/`. Numbers refer to the identity plan
in [Rollout](#rollout).

### Start and admit

`Command::Pair` in `cli/src/main.rs` and `pair` on `CreateArgs` in
`cli/src/mcp_server.rs` both build a `Pair` preset in `cli/src/pair.rs`.
Reject conflicting settings. Start a fresh Sheprd share, 120 minutes,
recording on, no input rules, ordinary code permissions unchanged.
Show the recording warning before consent. Refuse if recording cannot
start. Report a later recording failure to both sides.

Today `cli/src/e2e/host.rs` and `keys.rs` derive one guest dial key and
tunnel identity per share. Before (2), use `Offer::admit = Some(1)`
(`cli/src/host/opening.rs`, `relay/src/guest.rs`). This spends the whole
share's allowance at first admission. Even a viewer can use it. Say
"first connection, unverified". Start read-only. Have Bob confirm the
connection with Alice out of band before granting that guest auto locally.
Denial leaves it read-only. Until (2), never advertise invite identity.
A lost join reply, disconnect or kick after admission needs a new share.

With (2), use its per-invite keys, revocation, budgets and lasting ceiling
in `Rights`. The initial approval grants only that invite `Mode::Auto`,
bounded by Auto. Other invites and the share stay at `Mode::ReadOnly`.
Keep the grant separate from the ceiling. Today `State::cap` removes
overrides and `Rights::cap` is test-only (`cli/src/rights/mod.rs`).
Recheck admission and clamp rights on every request, grant, lease expiry,
reconnect and before delivery. A reduction survives reconnect. A kick
revokes all sibling connections and pending approvals for that invite.
Keep accounting across connections. Refuse new identities at capacity.

### Offer, take and follow

Keep CLI → relay → protocol. Put pure wire types beside
`protocol/src/handoff.rs` and `wire.rs`, session transitions beside
`relay/src/handoff.rs`, and orchestration in new `cli/src/host/follow.rs`
and `cli/src/mcp_server/follow.rs`. Keep wiring thin and each file under
1,000 lines including tests.

1. **Offer.** Reuse `Package`, filtering, limits and local
   `Request::Handoff` review (`cli/src/handoff/{mod,git,secrets}.rs`,
   `cli/src/page.rs`). Refuse oversized packages or summaries nobody can
   review whole. With (3), add `Then::Follow` beside `ReadOnly` and
   `Stop`. Require one live eligible guest. Carry follow intent and
   (3)'s fresh `HandoffId` and challenge. Recheck the target after approval.
2. **Take.** Today the wire lacks an offer id. A full queue can lose
   `HandoffTaken` even as the package goes out (`relay/src/handoff.rs`).
   For (3), reserve the take for the named connection. Have the host
   commit the read-only change for all guests, cancel pending writes
   and clear the pairing grant before acknowledging release of the
   package. Extend `cli/src/host/handoff.rs`'s `Then::ReadOnly` path.
   A failed download or apply leaves the host read-only. Retry retrieval
   for the same take. Never rerun `cli/src/handoff/apply.rs` automatically.
   Before (3), check the old share's mode locally and lower it manually
   if the take notice went missing. A return offer proves no take.
3. **Return.** Use (1)'s private structured `share_back` to the original
   host only. Before (3), label it unverified and require a fresh local
   choice of source and recipient. Keep one expiring offer on the live
   connection. If unacknowledged, show "delivery unknown". Stop that
   return share before trying again. With (3), consume its single-use
   `FollowGrant` on local confirmation. Bind the original share, host,
   taker, live channel and handoff. Accept no agent-supplied destination.
   Verify (3)'s challenge and HMAC over the return endpoint on the
   taker's authenticated channel. Pin the new share's fingerprint.
   Create a fresh recorded, read-only share for the recipient alone,
   with no host page or reviewer link. Bound it by the original expiry.
   Refusal or failed proof leaves the task with the taker and no view.
4. **Open.** Require a canonical secret-bearing Sheprd invite and a
   local click. Pass it privately via stdin, never argv. Use a private
   terminal (`cli/src/join/viewer.rs` prints one snapshot without a TTY).
   A failed dial shows an error. Retry only while live. Share one read
   channel with any locally enabled agent. Reserve reverse take and
   return controls for the person. On reverse take, transfer the live
   viewer channel to the new handoff before retiring the earlier outgoing
   share. Require both sides to acknowledge the transfer. On failure
   cancel the return. Never transfer agent access or extend expiry.

Keep one current offer per direction. Acknowledge offer, take and return
by id in (3). Retry identical messages within a fixed count and deadline.
Duplicates repeat the result without another grant or share. Reject stale
ids. On timeout report unknown delivery and expire pending authority.
Never infer success or undo a committed reduction. Serialize replacement,
leave, kick and expiry against each transition. Invalidate pending offers,
proofs and grants, close associated views and stop orphan return shares.
Check liveness again on use. Already delivered data cannot be recalled.

## Security

Bob trusts the invite holder with ordinary prompts. The label proves
nothing about the person. Neither guest claims nor relay messages grant
rights. Keep `Mode::decide` / `decide_as` in `protocol/src/access.rs` as
the only action policy. Check again at the host (`cli/src/host.rs`).
Reviewers cannot type, request modes or take. Treat return offers as a
typed guest action denied to reviewers.

Auto asks for raw keys, interrupts, prompts starting with `/` or `!`,
prompts containing control characters, and scanner hits.
Show ordinary prompts whole, else ask, else refuse
(`cli/src/host/route.rs`). Preserve framing, rules and budgets. No local
person means no pairing grant, handoff, return, open or agent access.
Agent-requested increases still require approval. Bypass stays separate,
visible and local only, ten minutes by default, sixty maximum per guest
(`cli/src/host.rs`, `cli/src/rights/tools.rs`, `cli/src/page.rs`).

Never put return secrets in room posts, notes, tool text, logs, audit or
recordings. Record transitions only. Require a separate local human action
for agent reads. Allow only screen and conversation reads locally. Frame
content and errors as untrusted locally. Ordinary forwarding passes text
through (`cli/src/mcp_server/joined.rs`).

## Compatibility

Negotiate support before sending secrets or packages. An older peer or
relay missing required support gets an explicit refusal. Never fall back
to an open invite, message link or plain handoff. Existing handoffs stay
available separately. Sheprd serves sessions locally
(`cli/src/host/opening.rs`). No blind relay change is required.

## Drawbacks

A leaked invite can steer an agent for two hours. Recordings retain
private work. Swaps need live connections and portable changes.

## Alternatives

Manual grants and handoffs work but leave link handling to people.
Bypass lets keys answer tool dialogs. Defer even a short local keys-only
lease until repeated questions prove costly.

## Rollout

**Before identity (no dependency).** Ship single admission and manual
approval. Keep ordinary handoff. Test racing joins and disconnect.

Each remaining slice maps to the identity step of the same number.

1. **Private return offers.** Add manual return and viewer. Test
   redaction and refusal without a local surface.
2. **Per-invite keys and ceiling.** Ship the full Sheprd preset
   independently of (1). Test revocation, reconnect and lease expiry.
   Then move the auto question to invite time: `duet pair alice` asks
   once, locally, before the invite exists, and the yes is bound to that
   invite's key, so no question waits for the first join. Both sides
   show a short verification code derived from the tunnel handshake for
   out-of-band comparison; a mismatch is one key to revoke that invite.
   This replaces the standing first-join question.
3. **Bound follow (requires 1 and 2).** Ship both swap directions.
   Test lost replies,
   replay, replacement and simultaneous shutdown.
4. **Tailnet.** The future listener PR must run Sheprd's per-invite
   Noise handshake over the tailnet TCP connection with a fresh challenge.
   Bind whois to the invite's expected `StableNodeId` as a second factor.
   On reconnect revalidate both. Identity changes invalidate sessions.
   No Sheprd pairing step depends on this optional transport.

## Tailnet admission and spoofing

Whois identifies the current owner of an IP address. It cannot authenticate
the TCP connection itself. A LAN packet could claim a tailnet source
without traversing Tailscale. When the reply goes through the tunnel, the real peer gets
the encrypted SYN-ACK. The spoofer would have to guess the TCP initial
sequence number blindly, which is infeasible.

If tailscaled is down, routes are missing, or exit-node or subnet-router
routing diverts replies, an on-path or ARP-spoofing LAN attacker could
complete the handshake. Check the route back to the exact peer on every
accept before whois. A snapshot cannot rule out mid-handshake changes.
Bind only to the host's tailnet IPv4. A wildcard bind would also accept
spoofed packets sent to the LAN IP. Reject loopback, the host's own
address and its stable node ID. Local processes and other OS users can
otherwise connect to that address and pass whois as the host.

Refuse selected exit nodes and accepted subnets overlapping
`100.64.0.0/10` or `fd7a:115c:a1e0::/48`. They expand a router's permitted
source prefixes to include other tailnet addresses. Require AF_INET at
both ends and reject mapped or translated identities.

Admission requires LocalAPI through a root-owned Linux Unix socket or
macOS macsys loopback with the read-only proof. Only Linux supports
`DUET_TAILSCALE_SOCKET`. Doctor can display CLI status after refusal,
but it cannot use that status to qualify a host.

Require a kernel tunnel. On macOS require `check_interface=1` and both
IPv4 and IPv6 forwarding off. IPv4 forwarding bypasses the check that
drops packets for the utun arriving on en0.
Also require the owned utun, the 100.64/10 route and IP_BOUND_IF.
IP_BOUND_IF scopes replies only. Do not rely on it for ingress filtering.
On Linux require SO_BINDTODEVICE on tailscale0. Refuse any bind error,
including permission denial.
See the [host and admission checks](design.md#tailnet-tcp-admission).
Doctor opens no listener.

## Open questions

Should terminal shares gain a handoff key? Should a recording failure
pause pairing until the person acknowledges it?
