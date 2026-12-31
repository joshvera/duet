# Shared threads: adapters

How each harness is connected to [shared threads](threads.md). None of it is built yet: Claude
Code comes with T2 and Codex with T3 ([Milestones](threads.md#milestones)).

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
| Claim | `UserPromptSubmit`. Refused only just after a turn that was taken over ends (see [Turns](threads.md#turns)) | Same |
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

## Later adapters

- **Pi**: duet's extension is already a client of `duet mcp`, and can queue
  messages and see turns. The likely next adapter.
- **agy**: its [hooks](https://antigravity.google/docs/hooks) give a
  transcript path, context before each model call, and a way to end the turn
  between calls. duet does not support agy at all today, so it needs
  installing and a transcript reader first.
