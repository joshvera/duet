# Shared threads

Status: proposed, nothing implemented. Date: 2026-12-30.

## Summary

Today duet shares **one agent**: guests watch or drive the host's session
(see [pairing](pairing.md)). A shared thread shares **the conversation**
instead. Each person keeps their own agent, on their own machine and their
own account, and all of them record to one log that every agent can read.

```
Pairing today                      Shared thread
Bob's agent <- relay <- Alice      Bob's agent   -> log <- Alice's agent
one agent, one machine             two agents, two machines, one log
```

Each machine keeps a full copy of the log and syncs it through a small
self-hosted server that stores only ciphertext. Nobody needs a live viewer,
since a teammate's work can be read from inside your own session. A thread
survives anyone going offline.

Use pairing when the work needs *Bob's* environment: his running processes,
ignored files or credentials. Use a thread when each person can run the work
themselves.

## Goals and non-goals

Goals for v1:

- Two to eight people in one thread, with Claude Code and Codex.
- Join from the session already running, once duet's hooks are installed.
- A teammate's words never start a turn and are never presented as yours.
- The server cannot read the thread. Queues, logs and what it keeps are bounded.
- A sync failure never blocks or loses the person's own prompt.

Not in v1:

- **Live file sync.** See [Files](#files).
- Pi and agy adapters. See [Later adapters](#later-adapters).
- Running a prompt on someone else's agent. That is pairing.
- Streaming partial answers, editing entries, branching a thread, accounts,
  or blame.

## Walkthrough

Bob asks his agent to share the work. duet asks *him*, on a local surface,
whether to record this session to a new thread. In a terminal he runs
`duet thread invite`, which writes Alice's invite to a private file, and he
sends it to her. Alice runs `duet thread join` in a terminal and pastes it
there, never into her agent. She then asks her agent to join the thread by its
id, and duet asks her to confirm that this session will be recorded too.

Bob prompts his agent, which takes the turn. His prompt, the answer and the
tool results are appended as they complete. Alice sees them in a
`duet thread watch` pane. If she prompts meanwhile, her agent takes over the
turn and Bob's is told to stop. What Bob's agent already did stays done.

Alice's agent is told "14 unread thread entries" and calls `thread_read`. They
enter her agent's context without a further question (see
[Trust and security](#trust-and-security)).

## Command line

```bash
duet thread serve --listen 127.0.0.1:7979 --name threads.example --data /var/lib/duet-threads
duet thread token NAME --data DIR      # on the server: let NAME create threads
duet thread create [--server URL] [--name LABEL] [--ttl-days N]
duet thread invite THREAD NAME         # owner
duet thread join                       # asks for the link, without echoing it
duet thread append THREAD --producer ID  # notes as JSON Lines on stdin
duet thread read THREAD [--after SEQ] [--max-bytes N]
duet thread watch THREAD [--json]
duet thread status [THREAD] [--at SEQ]  # --at: the log hash there
duet thread stop THREAD                # end the current turn without prompting
duet thread leave THREAD
duet thread remove THREAD MEMBER       # owner: drop a member, change the key
duet thread redact THREAD SEQ          # your own entry, or any as owner
duet thread close THREAD               # owner: no more appends or joins
duet thread delete THREAD [--server]   # local copy, or the server's too
```

- `--name` is the address people dial, as `HOST` or `HOST:PORT`, and may be repeated. A
  member's proof of identity names it, so another server cannot reuse that proof. A server
  dialled by another name says so before an invite is used up.
- `THREAD` is an id, never a credential. Links never go on a command line
  or to an agent.
- `--ttl-days` is the thread's whole life, from 1 to 30 days, and 30 if not given.
- There is no default server. `create` refuses until one is named with
  `--server` or `DUET_THREAD_SERVER`.
- Creating a thread also needs that server's token, from
  `DUET_THREAD_SERVER_TOKEN` or a `0600` file, never the command line.
- `invite`, `remove`, `close`, `delete --server` and redacting someone else's
  entry are the owner's, and need an interactive terminal. So do `join`,
  `stop`, `redact` of your own entry and `delete` of the local copy. Each asks there
  before acting, and refuses when input or output is piped or when any ancestor
  of the process is a known agent.
- **Deleting the owner's local copy ends the owner's role for good**, since nobody is left
  to invite them back. `delete` says so and offers `close` first.
- `create` in a terminal makes an empty thread and records no session. An agent
  then joins it by id. `thread_create` does both, after asking on a duet surface.
- `read` and `watch` print to a terminal for a person. Piped, their output is
  framed as untrusted, as `duet replay` does.
- `append` takes notes only in v1, so a script needs no turn. The caller picks
  a producer id and keeps it. A record is
  `{"v":1,"n":7,"entry":{"kind":"note","text":"..."}}`, where `n` counts up
  from 1 for that producer. Each gets a receipt, such as
  `{"n":7,"seq":412,"status":"stored"}`, or `duplicate` or `refused`.

The agent's tools in `duet mcp` are `thread_create`, `thread_join` (a thread
id this machine has already joined, never a link), `thread_read`,
`thread_post` (a note), `thread_status` and `thread_leave`.

No tool invites, removes, redacts, closes, deletes or stops a teammate's turn.
An invite opens the whole thread, so an agent steered by injected text must not
be able to issue one by accident.

**A terminal alone proves nothing.** Codex's own `exec_command` can run a command
in a real terminal and `write_stdin` can answer its question. So duet also
refuses when an agent is among the process's ancestors, walking all the way up,
through any program. [`harness.rs`](../crates/cli/src/harness.rs) looks up only
four levels and only through shells and launchers today. If the walk cannot
finish, duet refuses. A person typing in a shell their agent opened is refused
too, and uses another terminal.

This stops an agent that simply runs the command, in either harness. It does not
stop one that detaches first (a new tmux window, `launchctl`, a background
process whose parent has gone), an agent duet does not know, or a process that
types into another terminal or reads duet's files directly. All of those run as
your user, and this is not a sandbox.

## The log

### Entries

| Kind | Holds |
|------|-------|
| `prompt`, `reply` | What was asked, from what source, and the agent's final answer |
| `tool` | Name, input, output and status, each clipped to its head and tail |
| `note` | A message to teammates outside a turn |
| `turn_ended` | Why it ended (finished, interrupted, taken over, stopped), plus branch, commit and whether the tree is dirty |
| `gap` | Entries this machine could not record, and how many |
| `created` | Always the first: the owner's keys, a commitment to the first thread key, and when the thread ends |
| `member_added`, `member_removed`, `key_changed`, `closed` | Owner only. A removal carries the new key itself |
| `member_key` | A new member's own signing and ECDH keys, once each |
| `redacted` | Which entry was erased: its member, producer, `n` and ciphertext hash |

Reasoning is never recorded, as in shares today. Entries are written once,
complete. A tool call is appended when it finishes, not when it starts.

`create` starts from now. Importing the session so far can come later. Output
of duet's own thread tools is never recorded: a read would upload teammates'
entries again under the reader's name, redacted ones included.

A `prompt` is marked as typed by a person only when the harness says so. Claude
Code runs its prompt hook for scheduled tasks, subagent reports and messages
from other sessions, and its documented input has no field that tells them
apart. Until one is found, prompts are marked `source unknown`, and duet never
calls them the person's words. [Turns](#turns) says which of them may take over.

### Order and identity

The server gives each accepted entry the next `seq`, and that is the thread's
order. Each harness session or script is a **producer** with its own counter
`n`. Member, producer and `n` together identify an entry.

An entry is encrypted and signed once, when it enters the outbox, and those
exact bytes are resent until acknowledged. The server compares hashes: the same
entry answers `duplicate`, and a different one with the same member, producer and `n` is
refused. A machine restored from a backup can run into that, and then goes on under a
new producer. A refusal is only the server's word: the entry may still appear later.

An entry queued under an old key when the key changes is sent as it is. Its
author is still a member, and members keep old keys to read history. The cost is
that whoever has the old key can read it too (see [Encryption](#encryption)).

A CRDT is not needed. Entries never change, so one server assigning order is
enough, and an offline machine only queues.

### On each machine

SQLite in `$XDG_DATA_HOME/duet/threads/<id>/` (else `~/.local/share/...`),
directory `0700`, files `0600`, as for recordings:

- `entries`: the replica, in `seq` order.
- `waiting`: redacted entries not yet encrypted. They wait while this machine catches up
  to the newest `seq` it has a receipt for, while a full batch is encrypted and not yet in
  the log, and on the owner's machine until a removal or key change is in the log, also
  after a refusal. Otherwise they would be sealed under a key that a removed member
  holds. They count toward the outbox's limit.
- `outbox`: encrypted entries not yet acknowledged, each with the harness's own
  id for the event it came from, so a hook that runs twice records once.
- `cursors`: per agent session, how far that agent has read, plus ranges it
  skipped.
- `bindings`: which harness sessions record to this thread.

Sessions on one machine share the replica. Any duet process with the thread
open may send any producer's outbox, under a file lock and in `n` order for each
producer. The bytes are already signed, so it does not matter who sends them.
With no daemon, entries left by a closed session wait for the next such process.

The replica is plaintext so agents can read it. Disk encryption is the
person's, as for recordings.

### Read position

A cursor belongs to one harness session, not to a person: Bob's Claude Code
and Bob's Codex have read different things. It moves only when `thread_read`
returns entries to that session, never when a notice is shown or a pane draws
them. If the result is lost, the agent can read from an earlier `seq` again.
Entries left out of a first read stay listed as skipped, so `thread_status`
never claims an agent read them.

Cursors are mutable state, not entries. A machine publishes its own, at most
once every five seconds, so `thread_status` can say "Bob's agent has read up
to 412, except 30 skipped". It is a claim by that machine, for coordination only.

### Turns

One agent has the turn at a time, and **a prompt takes it**. Prompting while a
teammate's agent works takes over the turn and stops theirs.
`duet thread stop` ends a turn without starting another.

- The server holds the lease: holder, turn number, expiry. Each claim gets the
  next number, and the last claim the server orders wins.
- **Each claim has its own id**, made by the adapter. A prompt's first claim, its
  retries and its finish share one, so a retry gets the same answer and never
  takes over twice. An agent that carries on after it finished gets a new one,
  since the harness still reports the old prompt and that claim is over. Entries
  keep the harness's `prompt_id` or `turn_id` separately.
- **Every message names what it is about**, since any of them can arrive late or
  twice. A claim names the turn its hook last saw, and the server refuses it if
  the turn has moved on. A finish names its claim, and a claim that arrives
  after its own finish is refused. A renewal or a stop names its turn,
  and a turn that ended cannot be renewed.
- **A waiting hook asks again** when its claim is refused that way. So when two
  people prompt at once, the second takes over a turn they had not seen. Only a
  claim that nobody waits for is held to what its person saw.
- **A message typed in the middle of a turn** also names that turn, and does not
  ask again. If a teammate took over meanwhile, it takes nothing back.
- The new turn starts at once. It does not wait for the old agent to stop, since
  that can take a while or fail (see [Adapters](#adapters)). Until the old
  machine confirms, both people see "m2's agent may still be running".
- **Nothing is undone.** Tools that already ran stay run, edits stay, and a
  tool in flight finishes. Entries that arrive after a turn was taken over are
  kept and marked `late`, because they describe work that really happened.
- The person taking over is told whose turn it was and since when. Their agent's
  notice adds that the last turn may be unfinished.
- `duet thread stop` takes the next turn number too, with nobody holding it. So
  every takeover and every stop is newer than all work begun before it.

**Stopped is a state of the session, not only of its turn.** It begins whenever
an agent's turn ends and a newer turn or stop exists, **whoever ended it**: duet,
its person with Esc, or the agent by finishing. Text that no hook could stop ends
that way. Then:

1. **For two seconds every prompt there is refused**, with the reason "a teammate
   took over. Send it again to take over." Claude Code sends messages that were
   queued during the turn by itself as soon as it ends, also after Escape
   ([documented](https://code.claude.com/docs/en/interactive-mode)). Such a
   message looks typed, and would take the turn straight back. The person's text
   is in the refusal, which Claude Code shows to them.
2. **Until its person types, its tools are refused.** A subagent's report or a
   scheduled prompt can wake the agent, which may write text and do nothing else.

**The two seconds start when the turn has really ended**: at the last hook of that
turn, with none of its tools still open. A turn that duet's hook ends gets no
`Stop` hook, and tools in flight may still have to finish, so counting from the
hook's output could run out too early.

**The adapter may not know yet** that its turn was taken over when `Stop` runs. So
a claim made within two seconds of any turn's end says so, and names the turn
that just ended. The server refuses it if the turn has moved on or a teammate has
it. It does not ask again: its prompt is refused as in 1. Once the adapter learns
that the turn had been lost before it ended, 1 and 2 apply.

**An agent working without a turn can still be stopped.** That happens when the
server did not answer, or when an automatic prompt could not take over. Its
adapter keeps the number of the newest turn it knew of when it began, and any
newer turn or stop ends its work as if it had held one. `duet thread status` and
the watch pane list it: "m2's agent is also running, without the turn".

**An agent that carries on after it finished asks again.** Another `Stop` hook
can make it continue, as Claude Code's `/goal` does, after duet's own hook has
released the turn. The next tool hook with no open turn claims one under a new
claim id, takes nothing over and does not ask again. If a teammate took a turn
since, the agent is stopped. A background subagent that outlives `Stop` comes the
same way.

**The lease follows work, not the process.** It lasts 90 s. `duet mcp` renews it
every 30 s only while there is evidence that this turn is running: a hook from
it in the last 10 minutes, or a tool that started and has not finished, for up
to 2 hours. A session left open does not hold a turn.

| What happens | Then |
|---|---|
| Turn ends normally | The adapter records the final answer, then `turn_ended`, then releases the lease. If it had already been taken over, the session is now stopped |
| Person presses Esc | Same, with reason `interrupted` and no final answer |
| A teammate prompts, or anyone runs `stop` | The lease moves or ends now. The old holder's adapter stops its agent and records `turn_ended`. So does any agent working without a turn |
| A queued message is sent as a turn that was taken over ends | Refused, and its person is told to send it again |
| A subagent reports in a stopped session | Its tools are refused until the person types. It claims nothing, even if nobody holds the turn |
| Another `Stop` hook makes the agent carry on | It claims again under a new claim id, or is stopped if a teammate has prompted |
| The holder prompts again mid-turn | Same turn, same number. A finish hook for an earlier prompt does not release it. If another hook refused the later prompt, nobody says so, and the turn looks held until renewal stops after 10 minutes |
| Another session of the same person prompts | A takeover like any other |
| Claimed, but the turn never starts (Esc while hooks run, or another hook blocks the prompt) | No later hook arrives, so renewal stops after 10 minutes. The prompt is never uploaded. The teammate's turn it took over stays stopped |
| The turn ends but no finish hook runs (Claude Code's Ctrl+Enter) | The prompt that follows continues the same turn. If none does, renewal stops as above |
| Agent or machine dies | The lease expires. The next claimant records nothing for it |
| Lease expires while the agent still works (sleep, lost network, a long quiet spell) | At the next hook or on reconnect it resumes the same turn if nobody has claimed since, else it is stopped as taken over |
| Holder is offline when taken over | It works on until it reconnects, then is stopped. Its entries are `late` |
| Server unreachable at the prompt | After 2 s the prompt goes ahead without a turn, and the person is told. Its entries are queued as `late`. The hook leaves a withdrawal for its claim, which `duet mcp` sends before anything else on reconnect, so a claim still on its way takes over nothing once the withdrawal has arrived |

**A prompt is uploaded only once its turn has started**, shown by a later hook
with the same `prompt_id` or `turn_id`. Until then teammates see only that the
turn was claimed. Otherwise a prompt that another hook refused, perhaps because
it held a secret, would be published.

**Automatic prompts should not take over.** Claude Code also runs its prompt hook
for scheduled tasks, subagent reports and messages from other sessions, with no
field that says so. In a test, a stopped agent's own background subagent took the
turn back when it reported. So duet asks, in this order:

1. Does the text start with `<agent-message from=`, as Claude Code 2.1.358 writes
   a subagent's report (seen in a test, not documented)? Then it is automatic.
2. Does it match a scheduled prompt in the `session_crons` that `Stop` reports?
   Then it is automatic.
3. Is background work of a kind that reports back as a prompt still running,
   from `background_tasks` or tool hooks? Then it is in doubt, in case the format
   in 1 has changed. Only `subagent` counts until a test shows that another kind
   reports this way. A dev server (`shell`) or a `monitor` does not count, or a
   session with one would never take over again.
4. Otherwise it is typed.

An automatic prompt, or one in doubt, never takes over. If nobody holds the turn
and the session is not stopped, it claims it as usual. Else it runs without a
turn, or without tools in a stopped session. For one in doubt the person is told
to send it again if they typed it, and the same text sent again within a minute
counts as typed.

This stays a guess. A message from another session, or a report duet did not
expect, still counts as typed: it can take over, and it can wake a stopped agent.

The lease orders the conversation. It is not a lock on files, since each
person has their own checkout.

**These rules are model-checked** in [thread_turns.spock](specs/thread_turns.spock),
with messages to the server late, repeated or lost. No property fails for two
people with three prompts, two people with two prompts and two stops, or three
people with two prompts and one stop. That a turn is let go and that every agent
meant to stop does was checked for two people with two prompts and one stop.
Switching off any one rule breaks a property. Two gaps are modelled and accepted:
a claim that arrives before its withdrawal can still take over the turn its
person saw, and an agent that cannot be stopped works on.

The model is told which prompts are automatic and which were queued, where duet
has to guess. It has no clock: the two seconds, 10 minutes and 2 hours are not
checked, only that each wait ends. Answers from the server are read directly,
never late. It treats refused tools as no work at all.
With [spock](https://github.com/leostera/spock) 0.21.0:

```bash
spock check --max-memory 16G docs/specs/thread_turns.spock
```

## Components

Dependencies keep going from CLI to relay to protocol, with no new crate:

| Where | What |
|-------|------|
| `duet-protocol`, `thread/` | Entry, envelope and turn types, limits, and the one set of rules that says which entries are valid, signatures included |
| `duet-relay`, `thread/` | The server: WebSocket, SQLite store, leases, quotas, creator tokens |
| `duet` (cli), `thread/` | Commands, replica, sync, encryption, adapters |

The server is `duet thread serve`, separate from `duet relay`. The relay
[keeps no state on disk](deploy.md) and serves strangers. A thread server is
the opposite, and mixing them would weaken both statements.

`duet mcp` holds the connection for its session, so there is no new daemon.
Hooks are short-lived processes that reach it over a private Unix socket named
for the harness session id, which every hook is given. `duet mcp` serves tool
calls one at a time today, so hooks, sync and the lease must run beside that
loop and not wait for a slow call.

A session's binding is on disk. In a session that is not bound, the hook prints
nothing. In a bound one whose socket is missing or silent, it tells the person
that the thread has stopped recording and how to reconnect, once per outage. It
never lets a dead `duet mcp` look like a quiet thread.

New dependencies: `rusqlite` with bundled SQLite, `chacha20poly1305`, `hkdf` and `hpke`.
`p256`, already in the workspace, is added to `duet-protocol`, because server and
clients both check signatures. It does no I/O there. See
[Crates](threads-format.md#crates). Database calls run off the async threads.

The server commits durably (`synchronous=FULL`) before it acknowledges an entry or sends
it to anyone. A server that loses its newest entries, in a power cut or by restoring an
old backup, **ends its threads**: clients that have those entries stop, and say that
the server is behind.

## Adapters

An adapter does five things: record, tell the agent something is unread, claim
the turn, finish it, and stop a turn that someone else ended.

**Install.** `duet install` writes no hooks today. It would add them, and
`duet doctor` would check them. Codex skips a new or changed hook until the
person trusts it, and asks about it when it starts. The daemon's `hooks/list`
reports each hook's trust, for `duet doctor`. `thread_create` and `thread_join`
refuse until a hook has reported in from that session, and say how to fix it.

**Record.** From what the hooks are given, not from transcripts:

| Entry | Claude Code | Codex |
|---|---|---|
| `prompt` | `UserPromptSubmit`: `prompt` | Same |
| `tool` | `PostToolUse`: `tool_input`, `tool_response`. `PostToolUseFailure`: `error` | `PostToolUse`: `tool_input`, `tool_response` |
| `reply` | `Stop`: `last_assistant_message` | Same |

Claude Code documents that its transcript lags and may lack the final message
when `Stop` runs, and Codex that its transcript format
[is not a stable interface](https://developers.openai.com/codex/hooks). duet's
own transcript readers were built for bounded snapshots and keep no tool
output, so threads do not use them.

**Hooks do not carry all of a long output.** In tests, Claude Code gave the
first 30,000 characters and a `persistedOutputPath` to the full text, and Codex
about 10,000 characters of head and tail. For Claude Code duet reads the tail
from that file, since errors are usually at the end. An entry says when its
output was cut.

An MCP server writes its own tool's response, so it could name any file there and
have duet upload it. duet takes `persistedOutputPath` only from built-in tools,
and only for a regular file, not a link, inside that session's own directory.

Each event is recorded once, keyed by the harness's ids: `prompt_id` or
`turn_id` for prompts and replies, `tool_use_id` for tools. A tool call by a
subagent is recorded and marked as one. Not recorded in v1: text the agent
writes between tool calls, a tool cancelled by an interrupt, and Codex's hosted
tools, which run no hook. The consent text and `thread_status` say so.

**Tell the agent.** The hook adds one line in duet's own words, holding only
numbers and duet's member ids:

```
[duet] 14 unread entries in the shared thread (m2: 14). Call thread_read before you start.
```

It never carries a teammate's text or name. Codex adds hook text as
[developer context](https://developers.openai.com/codex/hooks), and Claude
Code wraps it in a
[system reminder](https://code.claude.com/docs/en/hooks). Both rank above
ordinary data, so a teammate's words there would gain authority. They come
through `thread_read` instead, as a tool result. This also avoids the hook
size caps (10,000 characters in Claude Code, about 2,500 tokens by default
in Codex).

**Claim and finish**, from each harness's documentation:

| | Claude Code | Codex |
|---|---|---|
| Claim | `UserPromptSubmit`. Refused only just after a turn that was taken over ends (see [Turns](#turns)) | Same |
| Finish | `Stop`, `StopFailure`, or `Interrupt` (2.1.335 or later) | `Stop` or `Interrupt` |

Codex gives an `Interrupt` hook 1 second by default and 3 at most, so it only
signals `duet mcp`, which does the recording.

**A turn that duet's hook ends in Claude Code gets no `Stop` hook**, nor
`Interrupt`. So the adapter records `turn_ended` when it sends that output, and
does not wait for one.

**Stop, in Claude Code.** Once `duet mcp` knows the turn is lost, the next hook to
ask gets one of these, with exit code 0:

| Hook | Output | Effect |
|---|---|---|
| `PreToolUse` | `permissionDecision: "deny"` **and** `continue: false`, with a `stopReason` | The tool does not run and the turn ends. `continue: false` alone would let it run |
| `PostToolBatch` | `continue: false`, with a `stopReason` | The turn ends before the next model call, once tools in flight finish |

`PostToolUse` is not used to stop: it runs only after a tool succeeds, so it
would never run once tools are denied. Inside a subagent, `continue: false`
stops only that subagent. Each one is stopped at its own next tool call, and the
main agent separately. A tool already waiting for its person's approval has
passed `PreToolUse`, so it still runs if they approve it after the takeover.
Text being written with no tool call finishes, unless duet can press Escape in
its pane (below).

**The reason must expire.** `stopReason`
[stays in the conversation](https://code.claude.com/docs/en/hooks). In a test an
agent read an old one after a new prompt from its own person, with no stop in
force, and refused to work. So it says: "This turn ended because a teammate took
over. A later message from your user starts a new turn." The notice on the next
prompt adds "You have the turn now." This wording is untested.

**Stop, in Codex.** The outputs above must not be shared with it. In Codex,
`continue: false` from `PreToolUse` marks the hook failed and **lets the tool
run**.

| Means | Works for | Effect |
|---|---|---|
| 1. `turn/interrupt` on the app server, with the hook's `session_id` and `turn_id` | Sessions on the shared daemon, which a plain `codex` starts by itself | Ends the turn, also in the middle of text. A stale turn id is refused |
| 2. Escape typed into the agent's pane | `codex --no-daemon` in a pane duet can reach, between tool calls | Ends the turn |
| 3. `PreToolUse` with `permissionDecision: "deny"` and a fixed reason, nothing else | Everything | The tool does not run. **The turn goes on**, and the model may try others |

duet always does 3, then tries 1. If the daemon answers `thread not found`, it
tries 2. An interrupt names its turn, so duet sends it even while an approval of
that turn is open. The dialog then closes unanswered, and nothing is approved.
That case was not tested. The end is confirmed only by the `Interrupt`
hook. A shell command that was already running is not killed by either and runs
to its end.

**Escape is a blunt tool.** It names no turn, so it lands on whatever is there. At
rest, one arms "edit previous message" in Codex and a second opens rewind. duet
presses it once per turn, and only when all of this holds:

1. **No tool of that session, or of its subagents, has started without
   finishing.** An approval or question belongs to a tool call, and Escape would
   decline it: a teammate's prompt must never answer your dialog. The harness's
   permission hooks are not enough, since Claude Code runs none for a sandboxed
   command's network request. So duet waits for the tool to finish, however long
   that takes. In Claude Code the next hook then ends the turn anyway.
2. The pane shows that agent, as [`Pane::shows_agent`](../crates/cli/src/pane.rs)
   checks now. That proves the process, not which session it displays, so duet
   does not press if that process has reported more than one session.
3. In tmux, `#{pane_in_mode}` is 0. In copy mode the key would go to tmux.
4. **Last, right before the key:** duet's hook state still says that this turn is
   running, and 1 still holds.

What remains: the turn can end, or a dialog open, between the last check and the
key. If an `Interrupt` hook then names another turn, duet tells the person that it
interrupted the wrong prompt. In Claude Code Escape also closes a menu, leaves the
transcript view or a selected footer row, or leaves INSERT in vim mode, and the
turn goes on. The one press is then spent, and the result is "may still be
running", as it is whenever no `Interrupt` hook arrives.

duet's own code types into tmux and Herdr today, while in Rex it only opens a
view beside the agent. T2 adds typing there. The tests used `rex send-key`, not
duet's code, and neither tmux nor Herdr.

**The pane must not come from the environment of a daemon session**, neither a
hook's nor `duet mcp`'s: both inherit that of the terminal that started the
daemon.

No tool or model-request hook ends a Codex turn. `continue: false` from
`PostToolUse` only replaces the tool's result, and `PreModelRequest` cannot
block. Hosted tools such as web search run no hook, and `write_stdin` does not
run `PreToolUse` again, so an agent can keep typing into a shell it already
opened.

**If neither 1 nor 2 is possible** (`--no-daemon` outside a known pane), a
takeover still happens, and is weaker:

1. The new turn starts at once, as always.
2. The old agent's further hooked tool calls are refused. It can still write
   text, use hosted tools and type into an open shell until its turn ends.
3. Its person is told, in the hook's warning and the watch pane, that the turn
   was taken over and to press Esc.
4. The person who took over sees "may still be running" until a `Stop` or
   `Interrupt` hook reports. duet never claims that it stopped.
5. What it still does is recorded as `late`.

In both harnesses a hook that crashes or times out lets the tool run. A takeover
is coordination between teammates, not a security boundary.

**Binding.** A session is bound by its harness session id. Resuming keeps the
binding. After `/clear` or a fork the id changes, recording stops, and duet
says so instead of guessing.

### Later adapters

- **Pi**: duet's extension is already a client of `duet mcp`, and can queue
  messages and see turns. The likely next adapter.
- **agy**: its [hooks](https://antigravity.google/docs/hooks) give a
  transcript path, context before each model call, and a way to end the turn
  between calls. duet does not support agy at all today, so it needs
  installing and a transcript reader first.

## Files

v1 syncs no files. An entry may say "fixed `parse.rs`" while your checkout
does not have the fix. What stands in:

- **A git branch.** `turn_ended` carries the branch, commit and dirty flag.
  Push and fetch as usual. duet never fetches, checks out or merges by itself.
- **A handoff patch**, for work not pushed. Use today's `share_handoff` in an
  ordinary share, reviewed by its sender, then `duet handoff apply`. It keeps
  its limits (256 KiB of patches) and its secret filter.

`thread_read` says in its own words only whether "m2's commit" is in the
reader's clone. The branch name comes from the teammate's machine, so it stays
inside the untrusted block, escaped and cut to 100 characters. A commit counts
only if it is exactly 40 or 64 hex digits, and the check runs with
`GIT_NO_LAZY_FETCH=1`, or a partial clone could contact its remote.

## Trust and security

### What teammates can do

A member can read everything in the thread, put text in it, and stop your
agent's turn, by prompting their own agent or with `duet thread stop`. They
cannot start a turn on your agent, type into it, answer its dialogs or read your
files. Your harness's own permissions still decide what your agent does.

**A teammate's session can steer your agent without you approving it.** Joining
by invite is the only gate. After that, everything any member's session records
reaches your agent when it calls `thread_read`: their words, their agent's, and
whatever that agent read, such as a hostile web page or file. duet does not ask
you per entry or per member, and does not hold anything back. Your agent then
acts with your files and your credentials, limited only by your harness's own
permissions. In a harness that approves its own tool calls, nothing stands in
between.

**This departs from duet's visibility rule.** [Visibility](design.md#visibility)
says a guest's input never reaches the host's agent unless the person saw it
first. Threads do not keep that promise, and pairing still does. Join a thread
only with people you would let prompt your agent, and whose agents you trust to
read the web.

What duet does do lowers the risk and removes none of it. As the
[threat model](design.md#threat-model-prompt-injection) says, framing does not
make a model immune.

- **Framed.** Entries arrive as `<duet-untrusted source="thread">`, defused by
  `injection::untrusted_block`, each with its member and kind. A teammate's
  prompt is labelled as theirs, not as a request to your agent.
- **Never in hook text.** Hooks carry only duet's own words, so teammates' text
  never gets developer or system authority (see [Adapters](#adapters)).
- **Never a prompt.** Entries wait until your agent reads them in a turn you
  started. They start nothing.
- **Marked.** `injection::scan` runs on the reader's machine, and a flagged
  entry is delivered with a warning naming the flags. It is a tripwire that
  misses things.
- **Visible.** `duet thread watch` shows every entry, for anyone who looks.

**Origin does not survive quoting.** When Alice's agent repeats something from
Bob's session, it is recorded as Alice's. The member on an entry says whose
machine recorded it, not where its content came from.

To stop receiving from someone, leave the thread or have the owner remove them.

### Consent and secrets

Sharing is opt-in for each session. `thread_create` and `thread_join` ask that
person first, saying what leaves the machine until they leave: prompts, answers,
and every tool call with its input and output. There is no partial setting.
Other sessions on the machine stay private, and nobody can turn on recording for
someone else. `thread_status` and the watch pane show that recording is on.

**Recognised secrets are redacted before anything is stored or sent**: in
`duet mcp`, on the whole field before it is clipped, and before the replica or
outbox is written. It applies to every field, inputs, prompts and answers
included. A match becomes `[redacted: <kind>]`.

| Rule | Catches |
|---|---|
| Secret file read or written | The whole input except the path, and the whole output, when `is_secret_path` matches a path in the input. Shell commands are split into words first, quoted commands and redirections included, so `cat .env` and `sh -c "cat .env"` match. `Write`, `Edit` and each file in an `apply_patch` count |
| Environment dump | The whole output of `env`, `printenv`, `set` or `export -p` |
| Known keys | What the handoff filter knows, plus `ASIA...`, `ya29...` and `hf_...` |
| Private keys | From the armor's first line to its last, or to the end of the piece. A last line with no first redacts from the start of the piece, since a tail can begin inside a key |
| Tokens | JWTs, and what follows `Bearer` or `Basic` |
| Credentials in URLs | The part between `://` and `@` |
| Assignments | The value after a name containing `key`, `token`, `secret`, `password`, `passwd`, `credential` or ending in `pass`, in shell, JSON or YAML form, if it has at least six characters |
| duet's own links | Join, host, tailnet, Sheprd and thread links |

The handoff filter alone misses most of these: it was a backstop for patches a
person reviews first, and here nobody does. The assignment rule is loose on
purpose: tried on the source of duet and spock, it matched 0.4% and 0.2% of
lines, almost all harmless, such as `password: SecretString`. That costs a
teammate's agent a few details. The six-character minimum keeps it there, and
lets shorter passwords through.

They will also miss secrets with no telling name or shape, and reads that hide
the file name, such as `cat .e*`, `F=.env; cat $F` or a script that opens it. The
consent text says so.

`redact` erases an entry afterwards: your own, or any for the owner. The signed
`redacted` entry names its target by member, producer, `n` and ciphertext hash. `seq` is
the server's word, so naming that would let a dishonest server point a real
redaction at another entry. The server and every replica that syncs erase the
content, encrypted and readable copies alike, the nonce and the outbox included, and
keep the signed header, so the log still verifies. If the nonce stayed, a member could
guess a short secret and check the guess against the header.

SQLite leaves deleted content in free pages and in its write-ahead log. So the server
and replicas run with `secure_delete=ON` and a truncating checkpoint after each
redaction **and each deleted invite record**, retried until no reader blocks it. A test
searches the raw files for both. This cannot reach backups, filesystem snapshots, or
what someone already read. Rotate the secret.

### Encryption

Entries are encrypted on each machine. This is in v1 because adding it later
would change the format and leave old plaintext on servers.

- **Thread key**: 32 random bytes made by the owner, never sent to the server
  unwrapped. Entries use XChaCha20-Poly1305 with a random nonce, bound to the
  whole signed header except the ciphertext's own hash. Each key has a public
  commitment, so an owner cannot give two members different keys under one number.
- **Invite**: a fresh 32-byte secret per person. As for Sheprd invites, both
  sides derive from it, by purpose: an admission token (the server stores only
  its hash), a signing key, and a key that wraps the current thread key, once.
- **Link**: `duet+thread://<server>/<thread>?owner=<fingerprint>#<secret>`. The
  fingerprint is the hash of the `created` entry.
- **Signatures**: ECDSA P-256, already a dependency, over the entry's header and
  ciphertext hash. The link's fingerprint pins the owner's keys, the first thread key,
  the thread's end and the format version. The owner signs `member_added` with the
  public key derived from the invite.
- **Joining**: the machine makes two random P-256 key pairs, one for signing
  and one for ECDH, and appends both public keys as `member_key`, signed by the
  invite's key. A second one for the same member is refused. **Only then** does the server
  hand over the wrapped thread key, and only to the new signing key. Before that, the
  invite shows headers and no content. So nobody can use a link to read without joining
  where everyone sees it. The new member can read at once.
- **Leaving the invite behind**: the server deletes the copy the invite wrapped as soon
  as the new member has stored the key. When the owner's machine next syncs, it starts a
  new thread key and wraps it to every member's ECDH key, in case the invite had leaked.
  No later key is ever wrapped by an invite.
- **Key wrapping**: HPKE (RFC 9180) with P-256, HKDF-SHA256 and ChaCha20-Poly1305, bound
  to the thread, member and key number. Every other key is derived with HKDF-SHA256.
- **Earlier history**: `key_changed` carries the previous key encrypted under
  the new one, so a member with the current key can read back to the start.
- **Unused invites** keep the key they were made with. If the key has changed
  since, the joiner sees entries up to that change, and duet says the rest, and
  recording, wait for the owner's machine. The server deletes the wrapped key of
  an expired or cancelled invite, and the owner's machine removes that invite from the
  log with the same entry as a member. That changes the key too, so any other open
  invite then has an old one.
- **What the server cannot do**: forge an entry, or add a member. The
  exception is a server that also holds a leaked link, which could show
  different members a different `member_key`.
- **What a dishonest server can do** besides withholding: move or end anyone's turn, and
  invent `late` marks and read positions, since those are its word and not signed.
- **Omissions**: each entry carries the hash of its producer's previous one,
  and the newest `seq` and log hash its author had seen. A gap, a reorder or
  two different histories show up once members exchange entries. A server can
  still withhold the newest entries, a removal or key change among them, so a
  dishonest one can delay a removal taking effect. Readers are told when an author had
  not yet seen a removal, or when an entry arrived while its author was being removed.
- **Removing a member** makes the server refuse them, cancels unused invites, and starts a
  new thread key wrapped for everyone left, all in one entry. If one of those invites has
  just been used, the entry is refused. The owner's machine sends it again at once without
  that person and asks only about them. Until the removal is in the log, it encrypts
  nothing new. The removed member keeps what they already had. With the server's data they
  could also read entries that were queued under the old key and sent after they left.
- **One owner**: v1 has no second owner. If the owner is gone, the others can read
  and write until the thread [ends](#lifetimes), but nobody can invite, remove, change the
  key, close, redact someone else's entry, or delete the server's copy before then. They
  start a new thread.
- **Transport**: `https` only, except to loopback. Tailnet access comes after v1
  (see [Milestones](#milestones)).

The server sees each entry's header: member and producer ids, `n`, turn and key numbers,
size, how much of the log its author had seen, and whether it is content or which
control entry it is, with its target. It also sees every member's public keys and when
the thread ends. It needs that to order entries, enforce owner-only actions and hold
back space. What a content entry is, thread labels and member names are encrypted.

| | Pairing over Sheprd | Shared thread |
|---|---|---|
| In transit | End to end | End to end, inside TLS |
| Stored on a server | Nothing | Ciphertext, until the thread ends |
| Server sees | Addresses, timing, padded sizes | Those (sizes not padded), plus the headers above, turn holder and read positions |
| Key leaks later | Past sessions stay safe | Everything under that key is readable, given the ciphertext |
| Copies | The host's, if recorded | Plaintext on every member's machine |

**A thread is therefore weaker than today's end-to-end shares**: it has no
forward secrecy, and it lasts. Any current key opens all earlier history.

**A leaked invite**, with an honest server, shows only headers without joining, and
nothing at all once it was used. Whoever joins with it first is a member until removed. With a
dishonest server, or its data copied in time, it opens the history without anyone seeing
it, up to the next key change, which follows the owner's next sync after it is used, and
entries queued under that key before it changed but sent after. What was already exposed
stays exposed. If the invite was already used, `duet thread join` says "already used,
tell the owner", and the owner is notified of each join with the new keys' fingerprint,
eight groups of four hex digits, to compare out of band.

A short [format specification](threads-format.md) is drafted and had two independent
reviews. It lists what a human cryptographer should still look at, best **before** T1 is
merged, since changing the format later is what encryption in v1 is meant to avoid. The
implementation is reviewed before release.

### Who may create threads

`serve` makes one creation token on its first run, writes it to a `0600` file and stores
only its hash. `duet thread token NAME` makes another for each person who may create
threads, and running it again for that name replaces it. Creating without one is refused.
Each token has its own quota, so one person cannot fill the server. Joining needs none.

### Lifetimes

| | Default | Most |
|---|---|---|
| Unused invite | 24 h, or until the thread ends, then the server refuses it | 24 h |
| Member's access token | 24 h. A new one at any time by signing a challenge, until removed | 24 h |
| Thread, in total, busy or not | 30 days after creation | 30 days |
| Idle thread on the server | 7 days after the last entry, a setting of the server | Until the thread ends |
| Turn lease | 90 s | 90 s |
| Server creation token | Until revoked on the server | |
| Local replica | Until `duet thread delete` | |

**A thread ends at most 30 days after it is created.** Its end is signed in the first entry
and cannot be moved, and `join` and `status` show it. The server then deletes the thread.
Every machine also stops recording, sending, fetching and claiming turns by its own clock,
so a server that carries on gets nothing new. Agents work on without the thread, their
people are told, and the local copy stays readable. To go on, start a new thread.

An invite admits one member once. After joining, the link alone cannot connect to an
honest server. Deleting the local copy also deletes that machine's keys, so duet warns
that coming back needs a new invite, which the owner cannot get. Tokens travel in a
header, never a URL, and are compared in constant time. Secrets on disk are `0600` and
held as `SecretString`.

## Limits

Starting values, to be tuned in prototypes. All are enforced by the server,
and by clients where they apply.

| What | Limit | Past it |
|------|-------|---------|
| Entry, encrypted | 64 KiB | Text is clipped with a note |
| Tool input and output | 8 KiB and 16 KiB, head and tail | Clipped with a note |
| Batch | 100 entries or 1 MiB | Split |
| Thread | 20,000 entries or 64 MiB | Refused as full, warned at 80% |
| Members | 8 | Invite refused |
| Connections per member | 8 | Newest refused |
| Appends per member | 120 a minute, burst 240 | Told when to retry |
| Watcher's queue | 256 entries | Disconnected, resumes from its `seq` |
| Outbox, `waiting` included | 5,000 entries or 16 MiB | Recording pauses, then a `gap` entry |
| One member's share of a thread | 32 MiB | Their appends refused |
| One creation token | 20 threads and 1 GiB | `create` and its threads' appends refused |
| Server | 200 threads and 4 GiB | `create` and appends refused |
| Replicas on one machine | 1 GiB in all | Joining another refused, warned at 80% |

Space is kept back in every thread, and again for the whole server, for `redacted`,
`member_removed`, `key_changed` and `closed`, so a full one can still be secured. The part
for `redacted` is separate. Any member can redact, and could otherwise use up what the
owner needs to remove them. A full thread is not trimmed, since dropping the start silently
would change what later readers see. Start a new one. The server also reuses the relay's
per-address limits and refuses upgrades that carry an `Origin`.

## Token cost

Whoever prompts pays for that turn, on their own account. Watching and
receiving cost nothing. What repeats is the history each agent reads.
Estimates use four bytes per token:

| When | Read | About |
|------|------|-------|
| Joining, first `thread_read` | At most 64 KiB | 16,000 tokens |
| Each later read | At most 24 KiB | 6,000 tokens |
| Notice, nothing unread | Nothing | 0 |

- The first read gives the newest whole turns that fit, oldest first, with
  tool names but no input or output, and says how many entries were left out.
  The agent asks for more with `thread_read { after, max_bytes, output }`. An
  entry larger than the read is cut, with an offset to continue from.
- What was read stays in that agent's context, so each later model call reads
  it again, normally at the cached price. Four members means four copies.
- No model writes a summary in v1. It would spend someone's tokens and turn
  untrusted text into text that looks like duet's.

## Compatibility

- The client and server exchange supported version ranges first, and refuse
  with a message naming which side to update. No fallback to plaintext.
- Unknown kinds of content are stored, synced and shown as "needs a newer duet". An
  unknown control entry stops an old client there, with the same message, since it may
  change who is a member or which key is current. Turn handling is not an entry kind, so
  an old client cannot miss it.
- Replicas carry a schema version, migrate forward only, and are left untouched when
  newer than the binary.
- Pairing, shares, relays and their links do not change. Older versions of duet refuse a
  `duet+thread://` link.
- `config.toml` rejects unknown keys, so a new key there would break an older
  duet on the same machine. The server comes from a flag or the environment
  until that is settled.

## Prototype results

[Their own page](threads-prototypes.md) has what was tried with Claude Code and Codex on
December 30, 2026, and [what is still open](threads-prototypes.md#still-open). In short,
stopping a teammate's agent works in both, but no hook stops Claude Code while it writes
text. Agents read the thread when told of it, and what they read steers them.

## Milestones

1. **T0, prototypes.** Done, except for the [open list](threads-prototypes.md#still-open).
2. **T1, log and server.** Starts with the format specification and its review. Then
   types, encryption, replica, `serve` and the commands, with the terminal and ancestor
   checks, and no agent. First, update `ecdsa` in `Cargo.lock` to 0.17.1, since 0.17.0
   is withdrawn, and run the format's test vectors. Tests: every rule and case listed
   [there](threads-format.md#test-vectors), resend after a lost receipt, crash between
   steps, two claims at once, a retried claim, a withdrawn claim, a takeover while the
   holder is offline or works without a turn, expired lease, a thread's end on a server
   that ignores it, forged, missing and reordered entries, every limit, erased content
   in raw files, an owner-only command run by an agent in a real terminal, and each
   secret rule against the cases the handoff filter misses.
3. **T2, Claude Code.** Starts by testing what happens to a queued message (first in the
   [open list](threads-prototypes.md#still-open)), since a rule in [Turns](#turns) depends
   on it. Then hook install and checks, recording, takeover, tools, watch pane, and Escape
   in the pane for text that no hook can stop. Escape works in tmux, Herdr and Rex. For
   Rex this extends `rex.rs`, which only opens views now: find the agent's pane, make the
   checks in [Adapters](#adapters), and press Escape. Tests cover each check, and each
   kind of pane.
4. **T3, Codex.** The same, with `turn/interrupt` first, then T2's Escape for
   `--no-daemon` sessions. Never takes the pane from a daemon's environment.
5. **T4, release.** Independent security review, cryptographic review of the
   implementation, deployment guide, README.
6. **After v1, first: tailnet access** to the server, reusing
   [its admission checks](design.md#tailnet-tcp-admission) instead of TLS.
7. **Later.** Pi, agy, importing earlier history, patches as thread
   attachments, then file sync as its own design.

## Prior art and licensing

This follows an idea made concrete by Zed Industries' Delta: agents on
several machines sharing one recorded thread. duet differs in having a server
people run themselves that cannot read the thread, and no file sync. Taking
over a turn by prompting works as it does there.

**The plugins.** Delta's [Pi](https://github.com/zed-industries/delta-plugins)
and [Claude Code](https://github.com/zed-industries/delta-claude) plugins are
AGPL-3.0, and duet is MIT. No code was copied into this design and none may be
copied into duet. Their source and public documentation were read while
researching it, so this is not a clean-room design. Implement from this
document and the harnesses' own documentation, not from the plugins.

**The terms.** Zed's
[General Terms of Service](https://zed.dev/terms), last updated
November 18, 2026 and read on December 30, 2026, cover Delta too. From
section 2.4, Restrictions:

> Customer will not (and will not permit anyone else to), directly or
> indirectly, do any of the following: (a) provide access to, distribute,
> sell, or sublicense any Product to a third party; (b) seek to access
> non-public APIs associated with any Product; (c) copy any element of a
> Product; [...]

The same section says an open-source component's own license applies in place
of the terms where that license requires it. Section 2.2 also limits use to
"internal business purposes or for individuals, for personal non-commercial
purposes".

How we read it, which is **not legal advice**:

- We found no clause in those terms or in the
  [Delta Product Terms](https://delta.dev/terms) that names competing
  products, reverse engineering or independent reimplementation.
- "Copy any element of a Product" is broad and undefined. It could be argued
  to reach a command layout, a record format or interface text. That is a
  reason to keep duet's own names and formats, and not to aim for
  compatibility with the `delta` CLI.
- The terms bind people who use the products. Contributors who do should not
  probe the `delta` binary, its database or its server traffic for this work.
- Anyone needing certainty, above all before commercial use, should ask a
  lawyer.

## Alternatives

- **Write adapters for Delta itself.** Much less work, since it
  [documents how to build a plugin](https://delta.dev/docs/cli/build-a-plugin),
  and it brings file sync. But it needs its accounts and hosted service.
- **Extend the room.** It is right for short messages, but it lives in memory,
  keeps 100 messages and ends with the share.
- **Store the log in git.** No server, but every entry becomes a commit or
  ref, history leaks into clones, and there is no lease.
- **Peer to peer.** No server, but both people must be online, which is the
  main thing threads add.
- **A plaintext server.** Simpler, with search and a web view, but whoever
  runs it reads everyone's tool output.
