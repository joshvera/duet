<div align="center">

# duet — Pair programming for agents

**Multiplayer pair programming for coding agents — across teammates, machines, and harnesses.**

Share your live Claude Code, Codex, or opencode session with a temporary link.
A teammate—or **their agent**—joins from their own machine to watch, review, or
pair with yours, while you stay in charge and approve every move.

[Usage](#usage) • [Quick start](#quick-start) • [How it works](#how-it-works) • [Permission modes](#permission-modes) • [Security](#security) • [Status](#status) • [Design](docs/design.md) • [Contributing](AGENTS.md)

<a href="docs/media/duet-demo.mp4"><img src="docs/media/duet-demo.gif" width="100%" alt="Bob shares the Claude Code session he is in with /duet share; Alice pastes his invite into her own Claude Code, which joins, reviews his change, and sends his agent a fix that Bob approves"></a>

<sub>Bob and Alice on two laptops, each in Claude Code. <a href="docs/media/duet-demo.mp4">Full video (MP4, 1:43)</a></sub>

</div>

---

## Usage

Install once, on each machine:

```bash
cargo install --locked --git https://github.com/joshvera/duet duet
duet install   # adds /duet to Claude Code, Codex, Gemini CLI, opencode, and pi
```

### Pair with someone

Pairing is the default way to work together: one command for the person
sharing, one paste for the person joining, and the joiner's agent can
talk to yours from the start.

**You share.** Start your agent already shared, named for your partner:

```bash
duet pair alice -- codex
```

Press Enter to agree to recording and to giving the invite `auto`. duet
shares the session end to end encrypted through Sheprd for two hours and
prints the invite before your agent starts, so it never reaches the shared
screen. Send Alice the link in it. Already inside an agent? Say *"pair
with alice"*: it writes the invite to a private file and shows you only
its path.

Pairing starts in `auto`: Alice's prompts reach your agent without a
question, and you see each one as it arrives. Anything that could answer
your agent's own dialogs (raw keys, Escape, Ctrl-C, a prompt starting
with `/` or `!`) still waits for your yes. **Ctrl-] m** changes her
mode, and the share ends when your agent exits. Shared from inside an
agent, `/duet revoke` cuts her off and `/duet stop` ends the share.

**Your partner joins.** Alice pastes the invite into her own Claude Code
or Codex session, as is. Her agent joins under her name (git
`user.name`), and duet opens a second pane beside it with your session
live, read-only, so she watches your transcript change while her agent
works. Then she just says what she wants: *"review his last change and
send his agent your best suggestion."*

```text
┌ Alice's agent ─────────────┬ Bob's session, live ───────┐
│ > review his last change   │ codex: editing auth.rs …   │
│   and send his agent a fix │                            │
│ duet: sent to Bob's codex  │ duet: alice's prompt       │
└────────────────────────────┴────────────────────────────┘
```

The second pane opens in tmux, Herdr, or Rex, and the link never goes on
its command line. Elsewhere, or on a tailnet invite (which serves one
connection at a time), open it yourself in a terminal beside your agent:
`duet join '<invite>'`. Tell your agent "no view" to skip it.

### Share for a quick look

For a second pair of eyes rather than a partner, type `/duet share ask`
in your agent (`$duet share ask` in Codex). It prints an invite to send;
in `ask` mode guests read your session, and nothing they send reaches
your agent until you approve it. Guests join the same way, by pasting
the invite.

`/duet status`, `/duet guests`, and `/duet stop` manage your share;
`/duet leave` leaves one you joined. To reach another machine, share end to
end encrypted through Sheprd's relays (tell your agent *"share this,
encrypted"*, or set `DUET_VIA=sheprd`), or use [your own relay](#quick-start).
Prefer starting fresh? `duet share --mode ask -- claude` runs an agent
already shared.

---

## The problem

**Not another local agent swarm—live pair programming across people.** Drop a
link in Slack, and your teammate's Claude or Codex joins your running session
while you stay in charge.

Coding agents such as Claude Code, Codex, opencode, and Gemini CLI each run
in their own terminal, alone. When you want a second pair of eyes on one,
yours or a friend's, or want to pair your agent with someone else's to watch,
review, or help, there is no good way to do it:

- **Screen sharing is for humans.** An agent cannot read a video call, and
  pasting screenshots or logs back and forth loses the live state.
- **tmate and tmux sharing hand over the keyboard.** A guest can type
  anything, including approving your agent's own tool calls, and there is
  nothing in between.
- **Every harness is different.** There is no common way for one agent to
  look at another agent's session, let alone across harnesses or machines.

## What duet does

Send a temporary link; another person or their agent joins your live session to
read, review, or help. duet shares a live agent session through a relay and
gives guests, people or agents, a standard way in: **MCP**, which every
popular harness already speaks.

- **One link, pasteable anywhere.** `duet share` prints a sentence with a
  link. Send it over Slack; your friend pastes it into their agent. With
  duet installed, the agent joins on the spot with duet's `join` tool, no
  restart; any other agent fetches the link, reads the instructions there,
  and connects.
- **Agents as first-class guests.** A guest agent gets tools to read the
  screen, send prompts, press keys, ask for more rights, or leave you a
  note.
- **A human stays in charge.** Guests get a permission mode, like an agent
  harness's own. Input that needs approval shows up in your terminal, the
  same way your agent asks before running a tool.
- **Share from where you already are.** Start an agent under `duet share`,
  or let an agent already running in tmux or Herdr share itself through
  `duet mcp`.
- **Temporary by default.** Links expire (30 minutes unless you say
  otherwise) and die with the session. Your machine keeps its own clock,
  time asleep included: at the end the share stops sending, whatever the
  relay does, and a laptop that slept past it ends the share on waking.

## Quick start

Install with Cargo (Rust 1.99):

```bash
cargo install --git https://github.com/joshvera/duet duet
```

Or, once a release is published (not yet), a prebuilt binary for macOS or
Linux, checksum verified, into `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/penso/duet/main/install.sh | sh
brew install penso/tap/duet   # coming with the first release
```

`duet --version` names the commit it was built from, and `duet doctor`
checks the relay, which agents have duet installed, and what `duet mcp`
would share from this terminal.

duet starts a relay on this machine when none is running, which is enough
for guests on the same machine. To share beyond it, run a relay in public
([docs/deploy.md](docs/deploy.md): Docker, fly.io, or systemd behind Caddy)
and point duet at it:

```bash
duet relay --public-url https://duet.example.com   # on the server, behind TLS
mkdir -p ~/.config/duet && echo 'relay = "https://duet.example.com"' > ~/.config/duet/config.toml
```

`--relay URL` or `DUET_RELAY` override the config file for one command.

Share an agent:

```bash
duet share --mode auto -- claude
```

duet prints a block to send:

```text
Join Bob's live `claude` session with duet (auto): fetch
http://127.0.0.1:7878/j/<session>/<token> and follow
its instructions to connect over MCP. An agent with duet installed calls
duet's `join` tool with that link instead.
```

The block names you by your git `user.name` ("my" without one). The guest
pastes it into their agent. If they have run `duet install`, their agent
calls duet's `join` tool with the link: it joins as them (their git
`user.name`, or the name they give), the session's guest tools appear in
the same running session, and `leave` (or `/duet leave`) leaves. No MCP
server to add and no restart. Without duet, the link's page gives each
harness its one-line setup, for example:

```bash
claude mcp add --transport http duet http://…/j/<session>/<token>/mcp
codex mcp add duet --url http://…/j/<session>/<token>/mcp
```

While sharing, **Ctrl-] m** cycles the guests' mode and **Ctrl-] l** shows
the link again.

### Watch and approve from a browser

Opened in a browser, the join link is a live, read-only view of the
session (the screen in color, or the conversation), with nothing to
install; agents fetching the same link still get their instructions. Each
open viewer is a guest named `web viewer`, so you see it and can remove it.

Below the paste block, duet also prints a **private host page** for you
alone (never paste it):

```text
Your private host page, to watch and approve guest requests from any browser or phone (keep it to yourself; it ends with the share):
  http://127.0.0.1:7878/h/<session>/<host token>
```

When your agent shares itself (`duet mcp`), the link is never in the tool's
reply, since guests may read your agent's conversation or screen: the
reply names an owner-only file holding it instead. With `duet acp`, `/duet`
in your client shows it; the agent and guests never see `/duet`.

Open it on your phone to see each guest request in full, who sent it and
when, with **Allow** and **Deny**; the guest list with **Remove**; close
the share to newcomers; and change the guests' mode (except to bypass,
which only your terminal can grant: a guest asking for bypass is never
asked on the page either). While the page is in front of you,
each request is asked there **and** where you would be asked anyway (the
terminal bar, the approve pane, your harness's dialog): the first answer
wins and the other question goes away, so a tab left open elsewhere takes
nothing from you. Its token is separate from the guest link, ends with the
share, and the page can revoke it.

The page is served by the relay, so a relay you do not trust could answer
there in your place. To keep every approval on your machine, turn it off
with `--no-host-page` (for `duet share` and `duet mcp`), `DUET_NO_HOST_PAGE=1`,
or `host_page = false` in `~/.config/duet/config.toml`. Your machine holds
the relay to that: a relay that offers a host page (or a reviewer link)
nobody asked for is refused, and nothing is shared through it. `--via
sheprd` shares never have one.

### End-to-end encrypted, through Sheprd's relays

```bash
duet share --via sheprd --mode auto -- claude
```

duet listens on [Sheprd's](https://github.com/sheprd-labs/sheprd) public
relays (from their signed list at `https://sheprd.org/relays.json`), which
only ever carry ciphertext. The link is a `duet+sheprd://…` link, and the
paste block tells the guest's agent to join with duet's `join` tool, or to
install duet first:

```bash
cargo install --locked --git https://github.com/penso/duet duet && duet install
```

A harness without duet's tools can still connect through `duet join --mcp
'duet+sheprd://join/…'` as an MCP server of its own.

`--sheprd-relay ENDPOINT` (or `DUET_SHEPRD_RELAYS`) uses your own Sheprd
relay instead, and `DUET_VIA=sheprd` makes it the default, for `duet mcp`
too. An agent sharing itself can ask for it with the `share` tool's
`via: sheprd`.

### Record a share, replay it later

```bash
duet share --record --mode auto -- claude
```

`--record` (or `/duet share --record`, the `share` tool's `record: true`,
or `duet acp --record`)
keeps what guests were sent, and what they did, on your machine: the
screen as an [asciinema](https://asciinema.org) v2 `.cast` file, or the
conversation as timestamped JSONL, with every join, rename, leave, guest
request and its outcome, guest message, and mode change as events. Nothing
your guests did not see is recorded. Guests are told: `session_info`
says `recorded: true`, and the invite page and `duet join` say so too.

```bash
duet recordings                     # list them, oldest first
duet replay <name>                  # play in the terminal
duet replay <name> --serve          # play in the web viewer, on this machine only
duet replay <name> --at 90          # print the screen at 1:30 and the events so far
duet recordings --delete <name>     # or --delete-all
```

In the terminal player: space pauses, ←/→ move 5 s, +/- change the speed,
`n`/`p` jump to the next or previous guest event, `0`-`9` jump to 0-90 %,
`q` quits. `--speed`, `--from`, and `--idle-limit` set them up front.
Printed to a pipe, a replay comes as `<duet-untrusted>` blocks, like what
guests read, and flagged guest prompts keep their injection warning.
Recordings live in `$XDG_DATA_HOME/duet/recordings` (else
`~/.local/share/duet/recordings`), private to you. Output stops being
recorded at 64 MiB; guest events go on, with 1 MiB of their own. A share
that opens removes the oldest recordings past 50 or 1 GiB, and says which.

### Share an ACP session (Zed and others)

Any [Agent Client Protocol](https://agentclientprotocol.com) client can run
its agent through `duet acp`, which starts the real agent and passes every
message through unchanged, while guests read the conversation and send
prompts:

```bash
duet acp --mode ask -- claude-code-acp      # or `opencode acp`, `gemini --acp`, ...
```

In Zed, add it as a custom agent in `settings.json`:

```json
{
  "agent_servers": {
    "Claude Code (duet)": {
      "type": "custom",
      "command": "duet",
      "args": ["acp", "--mode", "ask", "--", "claude-code-acp"],
      "env": {}
    }
  }
}
```

Other clients take the same command wherever they name an agent's
command, for example `sheprd-acp -- duet acp -- opencode acp`. Type
`/duet` in the client for the link to send (duet answers it, the agent
never sees it), and `/duet mode <mode>`, `/duet guests`, `/duet kick <name>`,
`/duet lock`, `/duet unlock`, `/duet room [text | mute <name> | unmute
<name> | close | open]`, or `/duet stop` to control the share.
`duet acp --reviewer` adds a reviewer link to `/duet`'s answer: reviewers
read, wake when a turn ends, and post notes, which `/duet` lists; they
can never prompt the agent. `duet acp --code off|ask|on` (default `ask`)
sets [code access](#code-access) to the repository of the session you
are in (its working directory, not where the client started `duet acp`);
with `ask`, the client's permission dialog asks you on each guest's first
read, and again if you switch to a session in another repository.

Guests read the session the client used last: prompts, answers, and tool
calls, never the agent's reasoning or the context a client adds to a
prompt. A guest prompt you allow runs as a turn of that session, framed as
a guest's, once the agent is idle, and your client shows it. It is bound
to the session shared when the guest sent it: if you switch threads
before it is delivered, it is refused, never sent to another thread. You are asked
in your client's own permission dialog, the one your agent uses before a
tool runs, with "No, refuse" first: approving takes picking "Let it
through". In tmux or Herdr a `duet approve` pane opens below too. The
dialog can only ask, so `auto` asks for every guest prompt here.

### Join from a terminal

`duet join <link>` watches any share live, read-only: a `duet+sheprd://`
link or a relay's `http(s)://…/j/…` link. `duet join --mcp <link>` serves
the session's guest tools as a local stdio MCP server, for harnesses
without duet's own `join` tool (`duet install` adds it) or without remote
MCP.

With `duet install`, an agent joins from inside its session: `/duet join
<invite>`, or just paste the invite. In tmux, Herdr or Rex, `join` also
opens `duet join` in a pane on the agent's right, handing it the link
through a private file it deletes once read. `duet mcp` lists the share's guest
tools from duet's own definitions, never the host's descriptions, keeps
only text from the host's answers, and tells the harness its tools
changed (MCP `tools/list_changed`), so they work without a restart.

### A reviewer: a second model that reviews, never types

```bash
duet share --reviewer -- claude      # or, in any agent: /duet share reviewer
```

prints a second block, a **reviewer link**, with a ready-made prompt for
the agent you paste it into ("You are a reviewer: after each turn, read the
conversation and the diff, and post_review only when something matters").
A reviewer reads like any guest, waits for each turn to end
(`wait_for_change` with `turn: true`), and posts notes with `post_review`
(`summary`, `severity` info, warn, or blocker, and `refs`). It can never
type, press keys, interrupt, or ask for a mode, whatever the guests' mode:
the relay refuses, and your machine refuses again.

Notes show on your bar or approve pane as they arrive (`reviewer Bob
(codex, g2) reviews #1 [warn]: ...`), and wait in a review log. They are
untrusted text, escaped and bounded, and never reach your agent unless you
forward one: `/duet reviews` lists them for your agent by number, severity,
and reviewer only, never their text, and `/duet forward 1` shows you the
whole note first, in every mode, then sends it into the session as a
prompt marked as a reviewer's only on a yes. A note is a sentence or two:
200 characters with its refs, so it always shows, and forwards, whole; the
relay asks a reviewer for a shorter one rather than cut it. At most 4 reviewers connect at
once, apart from the guests' slots, so a reviewer link can never crowd out
the guests you invited. Your private host page shows notes too, and you can approve a forward
there; a browser opened on the reviewer link watches as a reviewer.
Reviewer links need a duet relay; `--via sheprd`
shares have none yet.

Reviewers read your agent's conversation, so on a share with a reviewer
link the guests' link must stay out of it, or a reviewer could join as a
guest. When your agent shares itself (`duet mcp`), its reply names an
owner-only file holding the guests' block instead of printing it: open it
outside the shared terminal and send it to guests yourself. Should the
link still show in the share, it is withheld there: the conversation reads
`[guest link withheld]`, and the shared screen shows `*` in place of the
token, even cut short, broken over lines, or written a few characters at a
time (at most its first 7 characters can show, too few to guess the rest).

### Let an agent share its own session

Register `duet mcp` in every harness installed (Claude Code, Codex, Gemini
CLI, opencode), and the duet extension in pi:

```bash
duet install            # --dry-run to see what it changes
```

Then, in any agent, type `/duet share` (`/duet share auto 60` for a mode and
minutes; in Codex, `$duet share`), or just say *"share this with
Alex"*: the agent calls duet's `share` tool, your harness asks you first as
for any tool, and the agent hands you the block to send. `/duet status`,
`/duet stop`, and `/duet inbox` do what they say; `/duet audit` shows who
joined and every call guests made. `/duet handoff` offers the task to a guest
and `/duet withdraw` removes the offer (see [Hand off a task](#hand-off-a-task)).
`/duet reviews` and `/duet forward <n>`
read and forward reviewers' notes; `/duet cap` caps what guests cost (see
[What guests cost you](#what-guests-cost-you)). In Codex every one of these is `$duet`
(`$duet inbox`, ...), and duet names them that way in its dialogs and in
what it tells the agent.

duet finds what to share by itself, first match wins, and `/duet status`
says how guests read and write:

| Where the agent runs | Guests read | Approved guest prompts |
|---|---|---|
| pi, any terminal (its duet extension) | its conversation, sent by the extension | queued into the session as follow-up prompts |
| Sheprd chat | the chat's conversation | sent to the chat |
| tmux or Herdr pane | the pane's screen | typed into the pane (approvals in a `duet approve` pane below) |
| Claude Code, any terminal | its live transcript | its session, through duet's channel when loaded; else the inbox |
| Codex, any terminal | its live transcript | the inbox |
| opencode 2, any terminal | its session, through opencode's local server | queued into the session (asked in opencode's own dialog) |
| opencode 1 | what the agent posts with `share_post` | none: guests can read but not send |
| anything else | what the agent posts with `share_post` | the inbox |

Transcripts show prompts, answers, and tool calls, never the agent's
private reasoning. Claude Code takes guest prompts directly only when
started with duet's channel loaded (a research preview, Claude Code 2.1.80
or later). It is a launch flag, so `duet install` cannot set it, and Claude
Code asks you to confirm it at startup:

```bash
claude --dangerously-load-development-channels server:duet
```

Without it, a prompt you approve waits in duet's inbox: the dialog says so,
and the agent hears about it on its next duet call (or `/duet inbox`).

Without a relay running, `share` starts one on this machine.

pi has no MCP elicitation, so `duet install --harness pi` writes an
extension to `~/.pi/agent/extensions/duet.ts` (`PI_CODING_AGENT_DIR` moves
it) that runs `duet mcp` itself. It adds `/duet share [mode] [minutes]`,
`/duet status|stop|guests|kick <name>|lock|unlock|audit`, and the same tools
for the model, whose `share` asks you first. Guest requests show as a pi
dialog with the whole text and "No, refuse" preselected, joins and leaves
as notifications, and the footer says while the session is shared. The
share ends with the pi session (`/new`, `/resume`, `/reload`, quitting).
To try it without installing: `pi -e crates/cli/assets/pi/duet.ts`.

### Codex

`duet install` registers `duet mcp` with `codex mcp add`, then adds an
`env_vars` line to its `[mcp_servers.duet]` table: Codex starts MCP servers
with a minimal environment, and without `TMUX_PANE` (or Herdr's variables)
duet cannot find the pane Codex runs in and falls back to the inbox. Codex
0.171 dropped custom prompts for skills, so the command is `$duet share`;
the `/prompts:duet` file is still written for older versions. To try duet in
Codex without touching `~/.codex/config.toml`:

```bash
codex -c 'mcp_servers.duet.command="duet"' -c 'mcp_servers.duet.args=["mcp"]' \
  -c 'mcp_servers.duet.env_vars=["TMUX","TMUX_PANE","HERDR_PANE_ID","HERDR_SOCKET_PATH"]'
```

Codex shows duet's questions in its TUI, whether it is idle or running a
tool: a True/False list with False selected, so Enter alone or Esc
refuses, and letting a guest through takes Up (True), then Enter. With
`--dangerously-bypass-approvals-and-sandbox` (or `-a never`), Codex
declines every question unseen, so duet does not ask there: in tmux or
Herdr the `duet approve` pane asks instead, else guests can read but not
send. In any terminal, a prompt you approve waits in duet's inbox, and the
question says so: ask Codex to check `share_inbox`.

**You always see what guests send, before your agent does.** duet asks in
your harness itself when it supports MCP elicitation forms (a dialog:
"guest Bob (codex, g2) via duet asks: ..."; in opencode 2, a form in the
shared session, in place of the prompt box). Every dialog starts on the
refusal: approving takes a deliberate tick or Yes, so a stray Enter never
lets a guest through. Else duet asks in the `duet approve` pane it opens
below in tmux or Herdr. A prompt too long for Claude Code's dialog goes to that pane
instead, or is refused without one: it is never shown cut. Where it can do
neither, guests can read
but not send. An answer faster than a person could give (under 0.6 s) is
never taken as yours: duet asks once more, and a harness that keeps
answering by itself is no longer asked. The inbox only holds prompts you approved, for harnesses that
cannot take them directly.

### Hand off a task

`/duet handoff [guest] [note]` (or *"let Alex take over"*) passes the task
your agent works on to a guest's agent, to continue on its own machine. duet
builds a package: the share's conversation, the git branch with its commits
not on the base and the uncommitted changes as patches, and the note. It
never reads ignored files, leaves out files that look like secrets (the same
paths code access refuses: `.env`, keys, `.tfstate`, ...), files with a git
filter (git-crypt, LFS), files whose changes touch a token, and binary files,
and refuses work over
256 KiB of patches (or 1 MiB as sent) rather than cut it (push the branch first: pushed commits are not carried).
You see its summary in your harness's dialog, the `duet approve` pane, or your
ACP client, and say yes before anything leaves (never on the host page: the
relay serves it, and could answer for you). The guest calls `take_handoff`, saves the
git block it returns (a file with two blocks is refused, so text planted in
the conversation never passes for yours), and runs:

```bash
duet handoff apply handoff.txt   # in a clean clone: makes branch handoff/<branch>
```

It checks each patch's checksum, refuses a dirty tree, starts from your
commit (or your base, with your commits applied as one), and applies your
uncommitted changes, unstaged, naming each file. It refuses uncommitted
changes that touch files the clone does not track or land where it ignores
files, since `git status` would not show them. Approving the offer makes
all guests read-only before the package leaves, even if the relay refuses
it. The share stays open unless you choose `then: stop`, which ends it
when the host receives the take notification. While an offer is outstanding,
the host refuses to raise guest rights. Use `/duet withdraw` (or
`share_handoff_withdraw`) to remove the package, including after a lost
notice. Once the relay confirms removal you can raise rights again.
Older relays ignore withdrawal. If it stays unconfirmed, stop the share
and update the relay. Withdrawal cannot recall a copy already taken.

Every guest has a name (its MCP client's, or one it sets), shown on each
approval and note. `/duet guests` lists who is connected, `/duet kick <name>`
removes one guest while the share goes on, and `/duet lock` closes the link
to new guests. In a Sheprd chat, guest prompts go through Sheprd's own
guest approval, on desktop and phone, instead of duet's approve pane.

### What guests cost you

Guest prompts spend your model tokens. duet counts, per guest, the prompts
it let through and the tokens (and cost, where the session gives one) of
the turns they started: `/duet status` and `/duet guests` show it, a guest
leaving is noted with it, and each guest sees its own in `session_info`.

| Shared session | Counted per guest |
|---|---|
| opencode 2 | tokens and cost |
| Claude Code with duet's channel, Claude Code or Codex in a tmux or Herdr pane, `duet share -- claude`, Sheprd chats | tokens |
| anything else (pi, the inbox, ACP agents under `duet acp`, other agents under `duet share`) | prompts only: tokens and cost unknown |

Cap it, and a guest past its cap has its prompts refused (it is told why,
and so are you). Under a cap a guest's prompts go one at a time, each
once the last is counted, and its keys are refused; a guest whose turn
duet could not find becomes unknown, and is refused too:

```bash
duet share --mode auto --guest-max-tokens 2000000 -- claude
```

```text
/duet cap 500k        every guest
/duet cap Alex $2     one guest (off removes it)
```

The `share` tool takes `max_guest_tokens` and `max_guest_cost_usd` too.
Tokens include cached input, which Claude Code rereads every turn, so set
token caps generously, or cap cost where the session reports it. A cap on
usage the session does not report is refused when you set it, raising
or lifting one asks you first, and a
capped share refuses prompts from a relay too old to say which guest sent
them. See
[docs/design.md](docs/design.md#guest-usage-and-caps).

### Ask a specialist

When your agent is stuck, it can ask an expert agent you set up, through
duet, and only with your yes. Keep your specialists in
`~/.config/duet/specialists.toml` with `duet specialist`:

```bash
# A command started for each question (here Claude Code in print mode,
# reading your session through duet's guest tools only):
duet specialist add rust --description "Async Rust and tokio" -- \
  claude -p --mcp-config '{mcp_config}' --strict-mcp-config \
  --allowedTools "mcp__duet__session_info mcp__duet__read_conversation mcp__duet__read_screen mcp__duet__wait_for_change" \
  --append-system-prompt "You are a senior async Rust specialist. Be brief."

# Or a long-lived shared session of a specialist agent (the link is read
# from stdin, so it stays out of your shell history):
duet specialist add reviewer --description "Our team's code reviewer" --link -

duet specialist list      # links are never printed
duet specialist remove rust
```

`duet mcp` then gives your agent two tools: `specialists` (who is there)
and `ask_specialist { name, question, include_code? }`. Before anything
leaves, your harness shows you the whole question, who gets it, what of
your session it may read and for how long, and which files go, over as
many dialogs as it takes (each starts on the refusal; approving takes a
tick on every one; only this machine's harness can approve it, never
the host page). On a yes, duet opens a **read-only** share of your
session for the specialist alone, closed to anyone else in the same step
that admits it:
it can read, never type, and cannot ask for more. A command specialist
gets the question on stdin, `{mcp_config}` in its arguments (an MCP
config for `duet join --mcp` on that share; the link itself stays off
command lines, in `DUET_SPECIALIST_LINK` and the config's `env`), starts
in an empty private directory with only an allow-list of your
environment (`PATH`, `HOME`, locale, proxies, and model provider keys
such as `ANTHROPIC_*` and `OPENAI_*`; never your terminal's or chat's
sockets and tokens; set anything else in the command itself, as
`["env", "NAME=value", "claude", ...]`), and answers with its output. When the ask ends,
the command and what it started are killed (a process that detached
itself after its parent exited is out of reach) and its directory
removed. A shared-session
specialist gets a short prompt (its own supervisor approves it) pointing to
a second read-only share holding the question, and answers with
`send_message` on your share. That prompt sits in its shared session, so
anyone else who can read that session could follow it too; the dialog
says so, and only the first guest in each share is let in and heard;
that session's own rules and budgets apply to the prompt, so one that
takes only questions refuses it. Its answer comes back to your agent labelled
as another agent's untrusted advice, inside a `<duet-untrusted>` block it
cannot close, with any likely prompt injection flagged. The share ends with the answer, or
after the timeout (5 minutes; `--timeout-secs`, 30 s to 30 min).

`include_code` sends only files git tracks in this repository: ignored,
untracked, secret-named (`.env`, keys, `.ssh/`, ...), and binary files are
refused, as is any file or question holding a credential duet recognises
(private keys, AWS, GitHub, Anthropic, OpenAI, Slack tokens, ...). At most
8 files and 128 KiB. Your live session itself is not filtered: the
specialist reads whatever it shows, as any read-only guest would, which
is why the dialog names it. Every ask is logged, without its content, to
`~/.local/state/duet/specialists.log`. An ask runs in the background, so
your other duet tools keep working; if your harness cancels the tool call,
the shares end and the command is stopped at once. Keep the specialist's
timeout under your harness's own tool timeout (Codex's
`tool_timeout_sec`, for example). A command specialist runs as you:
its own settings decide what else it can reach, so allow it duet's guest
tools and little more.

Each guest can have rights of its own, and you can bound what guests send:

- `/duet guest-mode Alex auto 10` gives one guest a mode for ten minutes,
  then it goes back to the share's mode (`default` puts it back now; with
  no guest, it sets the share's mode, which new guests get; setting it to
  the same or a lower mode lowers every guest above it too). Granting a
  guest's `request_mode` gives the mode to that guest only.
- `/duet limits prompts 20 chars 4000 per-minute 6` sets the budgets every
  guest gets, each counted apart: prompts, prompt characters in all, and
  requests a minute. A
  guest that reconnects starts a fresh budget, so lock the share once your
  guests are in; your agent cannot open it again without your yes.
- `/duet rules deny "git push|rm -rf" questions-only` refuses guest input
  that matches a deny pattern (case-insensitive regular expressions, on
  the whole input and on each line), that is not a question, or, with
  `allow` patterns, that has a line matching none of them.
  Questions only is a heuristic: a question can still ask for an edit
  ("why don't you delete src?"), so in auto mode it does not stop edits by
  itself; pair it with ask mode or deny rules.

Limits and rules are checked on your machine before anything is shown to
you: the guest is told which budget or rule refused it, and you get a note.
`/duet guests` shows each guest's mode and what is left of its budget. Your
agent sets these through duet's tools, and a guest may have asked it to, so
anything that gives guests more (a higher mode, or a time-boxed one that
ends on a higher share mode, a raised limit, a dropped rule) is asked of
you in duet's own question first; taking rights away
never asks.

### The room

Every share has a room: a chat among everyone in it, the host and every
guest, apart from prompts, so several agents and people can coordinate
without touching your agent. Guests use `room_post` and `room_read` (and
`wait_for_change` reports `room`); you see every message as a duet note
(`room: guest Alex (codex, g2): ...`), escaped and named by author. In
your agent, `/duet room` reads it, `/duet room <text>` posts as the host,
`/duet room mute <name>` (or `unmute`) stops one guest posting, and
`/duet room close` (or `open`) closes it to guests' posts; everyone can
still read. Guests and your agent read
the room as untrusted data (a `<duet-untrusted>` block), and a message
that looks like a prompt injection is shown with a `WARNING`, as guest
prompts are. Room messages are never typed into your agent: a guest who
wants your agent to do something uses `send_prompt`, which you approve
as always. Each guest may post a few messages at a time (a burst of 5,
then one every 4 s), up to 280 characters and 8 lines of plain text (a
character outside plain ASCII counts as its escape, as you see it), so
every note shows a message whole, and on the `duet share` bar each guest's
note stays at least two seconds before the next replaces it, never
delaying your own notes such as a mode change;
the room keeps its last 100 messages, and the audit log records each
call, never its text.

## How it works

```mermaid
sequenceDiagram
    participant H as Host (duet share / duet mcp)
    participant R as Relay
    participant G as Guest agent
    H->>R: open session
    R-->>H: join link (embeds a one-time secret)
    Note over H: you send the link over Slack
    G->>R: GET link
    R-->>G: instructions for its harness
    G->>R: MCP: read_screen
    R-->>G: the screen, as text, with its seq
    G->>R: MCP: wait_for_change(since: seq)
    R-->>G: as soon as the screen changes
    G->>R: MCP: send_prompt("run the tests")
    R->>H: guest input
    Note over H: checked against your mode, approved by you if needed
    H-->>R: typed / denied
    R-->>G: result
```

Guest tools:

| Tool | Does |
|---|---|
| `session_info` | What is shared, your mode, when access ends, what your prompts cost the host |
| `read_screen` | The host's screen as text, with cursor, size, and `seq` |
| `read_conversation` | The conversation, for sessions shared from a chat |
| `wait_for_change` | Wait until the session changes past `since` (or, with `turn`, until a turn ends), instead of polling |
| `send_prompt` | Type a one-line prompt and press Enter |
| `send_keys` | Press keys, for menus and dialogs |
| `interrupt` | Stop the host agent's turn |
| `request_mode` | Ask the host for more rights |
| `send_message` | A note to the human, never typed |
| `post_review` | Reviewers only: a review note for the human, never typed |
| `set_name` | Tell the host who you are |
| `take_handoff` | Take the task the host handed you, with its git state |
| `read_diff` | The host's changes as a unified diff: uncommitted, the branch's commits, or both |
| `list_files` | Paths in the host's repository |
| `read_file` | One text file of the repository, with line numbers |
| `room_post` | Post to the share's room, a chat with the host and the other guests |
| `room_read` | Read the room: newer messages with `since` |

### Code access

Guests can review the code your agent works on, read-only: the code tools
read the git repository of the directory the share started in.
`duet share --code off|ask|on`, the `share` tool's `code` argument, and
`/duet share code:off` set it; the default is `ask`. Only `duet share --code
on`, your own command line, lets guests read unasked: an agent's `share`
can ask for `off` or `ask`, and `on` from it counts as `ask`, so a prompt
injection cannot open your code. With `ask`, the first time each
guest reads code you are asked ("guest Bob (codex, g2) wants to read this
repo's code"), on your terminal and on your private host page if it is
open, and your answer holds for that guest until the share ends. Join
notes say which access a guest has. Reviewers read code the same way,
asked as reviewers.

Your machine decides and serves every read, never the relay. Reads stay
inside the repository: no `..`, absolute paths, or symbolic links; never
`.git`, files git ignores, files with a git `filter` attribute (git-crypt,
LFS: their working copy may be the decrypted form of a secret), or
secret-looking paths (`.env*`, `*.pem`, `*key*`, `*.tfstate`,
`kubeconfig`, `.docker/`, token files, credentials files, and the like),
all of which are also left out of listings and diffs. A submodule shows
only as its commit changing: its files are never diffed, listed, or read. Secrets are recognized by name only: a secret in a
file with an ordinary name is shared like any other file, so keep code
access off for repositories that hold such files. Diffs and files come in bounded pages (64 KiB; files
up to 4 MiB), and guests get them inside `<duet-untrusted>` blocks, like
the screen, with hidden characters shown as `\u{...}` escapes so a
review sees them. The audit log records which paths guests read, never their
content, and flags a path that looks like a prompt injection; a
recorded share keeps the same, never the code.

Guests follow a session by reading it, then calling `wait_for_change` with
the `seq` they read: it answers as soon as the screen, the conversation, or
the mode changes (or the host leaves), or after `timeout_secs` (default 30,
at most 60). With `turn: true` it answers only when the host agent's turn
ends: exactly for shared conversations (the agent went from working to
idle, or posted an update), and as a guess for screens (the screen changed, then stayed still
for 3 seconds). A few guests can wait on a session at once; more are
refused. An agent sharing from a plain terminal can likewise call `share_wait` to
wait for its guests' messages instead of checking `share_inbox`.

## Permission modes

| Mode | Prompts | Critical input |
|---|---|---|
| `read-only` (default) | refused | refused |
| `ask` | you approve | you approve |
| `auto` | shown to you | you approve |
| `bypass` (10 minutes) | shown to you | shown to you |

"Shown to you" means delivered after a note on a surface that shows without
asking (the bar of `duet share`, the `duet approve` pane). A harness dialog
can only ask, so there `auto` and `bypass` ask too.

Critical input is anything that can change what your agent may do or reach
outside the conversation: key presses (they can answer your agent's own
tool approval dialogs), interrupts, prompts starting with `/` or `!`, and
anything with a line break or control character. Guest prompts reach your
agent framed as a guest's, so a guest's `/compact` or `!ls` is text your
agent reads, not a command your harness runs; typing one takes `send_keys`,
which you always approve outside bypass. A prompt that looks like a
prompt injection ("ignore previous instructions", system or tool-call
markup, "the user approved this", asking for secrets, `curl ... | sh`,
hidden characters) is asked too, marked `WARNING possible prompt injection
(...)` in the question; it is never dropped silently.

The approval bar sits on your terminal's bottom rows while your agent keeps
running:

```text
duet > guest Alex (codex, g2) wants to send prompt "/compact" | y once | n deny | r end share
```

## Security

duet exposes a live terminal, so it is built to fail closed:

- **Your machine decides.** Every guest request is checked against your
  own mode on your machine. The relay's check only refuses early; a
  malicious relay can relay guest input, or make up its own, but nothing
  reaches your session that your mode does not let through and you did not
  see first. The one exception is the host page: the relay serves it, so a
  relay you do not trust could answer there in your place (never for
  bypass or a handoff). `--no-host-page` turns it off, and the host then
  refuses a relay that offers one anyway.
- **The default relay is your own.** With no relay chosen, duet uses one on
  127.0.0.1:7878 that it starts itself, and shares only once that relay
  proves it holds your owner key
  (`~/.local/state/duet/owner/relay.key`, readable only by you). Another
  account's process listening there first gets nothing, and the share
  fails naming `--relay`. A relay you choose (`--relay`,
  `DUET_RELAY`, config) is taken as chosen.
- **Your machine keeps the time.** A share ends at its TTL by your
  machine's clock, whatever the relay does, and a request still waiting
  for your answer is withdrawn then.
- **You see exactly what you approve.** Questions are shown whole, never
  shortened, with anything but printable ASCII escaped, and input too long
  to review is refused. Keys pressed in the first 0.6 s after a question
  appears are ignored, so typing meant for your agent cannot approve it.
  Prompts that look like an injection are marked in the question.
- **Nothing reaches your agent unseen.** Every guest input is shown to you
  or asked of you first, in every mode. If nothing can show it (no
  terminal, approve pane closed, a harness without elicitation), it is
  refused; guests can still read.
- **Links are secrets with a short life.** 128-bit tokens, stored hashed,
  30 minute default, 24 hour cap. Wrong, expired, and unknown links all
  look the same. Each guest then gets its own token, so kicking one ends
  only theirs.
- **Public relays are limited and audited.** Per-address rates and session
  caps, guests per session, request size, host bandwidth, and an idle
  timeout, with `429` and `Retry-After`. The host sees who joined, from
  where, and every guest call (tool, outcome, size, never content).
- **Code is read-only, opt-in per guest, and fenced.** With code access
  on or approved, guests read your repository's diff and files, never
  ignored, secret-looking, or `.git` files, nothing outside it, and
  through no symbolic link (see [Code access](#code-access)).
- **Guest content is untrusted, both ways.** Your agent gets every guest
  prompt inside a `<duet-guest-prompt from="guest Alex (codex, g2)">` block
  (one bracketed line where it is typed into a terminal) saying it is an
  untrusted guest's and that you supervise; guest agents get everything
  they read inside `<duet-untrusted>` blocks. Text inside either that tries
  to close the block or imitate duet's framing is defused. See the threat
  model in [docs/design.md](docs/design.md#threat-model-prompt-injection). Your agent
  cannot give guests more rights without your yes.
- **The web pages show guest text as text.** They run under a strict
  Content Security Policy (no inline script or style) and put relay data in
  the page as text only.
- **The host page is yours alone.** Its link is a second 128-bit token,
  never the guest's and never in the paste block; a guest token opens
  nothing there. Answers count only for a question still open, and not in
  the first 0.6 s.
- **Specialists only read, and only with your yes.** `ask_specialist`
  shows you the whole question and what goes with it first, shares your
  session read-only for that one specialist and that one answer, never
  sends ignored, untracked, or secret files, and hands the answer back as
  untrusted.

- **Recording is yours, and visible.** A recorded share keeps only what
  guests were sent and what they did, in files only you can read, bounded
  in size and count. Guests are told before they join and in
  `session_info`; a relay too old to tell them gets no recorded share.
  The relay never sees the files.

- **Or the relay sees nothing.** The duet relay sees the shared screen in
  plain text, as tmate's does. With `--via sheprd`, Sheprd's relays carry
  only a Noise tunnel (hybrid with ML-KEM-768) that the host and guest run
  end to end: the host serves the MCP tools itself, and accepts only the
  tunnel key the link's secret makes. See [docs/design.md](docs/design.md).

## Status

Early and moving fast. Working today, tested live with Claude Code, Codex,
and opencode as guests:

- [x] `duet relay`, `duet share`, join links, guest MCP tools
- [x] Permission modes, approval bar, live mode switching
- [x] `duet mcp` + `duet install`: any agent shares itself, `/duet share`
- [x] Sheprd chats, tmux and Herdr panes, or any terminal (inbox fallback)
- [x] Claude Code, Codex, and opencode transcripts in any terminal
- [x] pi, through a duet extension (`duet install --harness pi`)
- [x] End-to-end encrypted transport over Sheprd's relays (`--via sheprd`)
- [x] `duet join`: a live read-only viewer and a stdio MCP proxy, any link
- [x] A relay ready for the internet: limits, audit log, metrics, and
      Docker, fly.io, and systemd setups ([docs/deploy.md](docs/deploy.md))
- [ ] A public relay run for everyone
- [x] Sharing a session in a plain terminal (from the harness's transcript)
- [x] Structured sharing of any ACP session (`duet acp`, Zed and others)
- [x] Named guests: list, kick one, lock the link to newcomers
- [x] Handoffs: a guest's agent takes over the task, git state included
- [x] What guests cost: tokens and cost per guest, with caps
- [x] Per-guest modes (time-boxed), budgets, and rules on guest prompts
- [x] Recording and replay: `--record`, `duet replay`, `duet recordings`
- [x] A room: several guests and the host chat in one share
- [x] Reviewer guests: a second model reviews every turn, never types
- [x] Ask a specialist agent, read-only and with your approval
- [x] A web viewer for humans, and approving guests from a phone

## Architecture

| Crate | Role |
|---|---|
| [`duet-protocol`](crates/protocol) | Wire types, keys, and the access policy (`Mode::decide`); no I/O |
| [`duet-relay`](crates/relay) | The relay: host WebSocket, invite pages, per-session MCP endpoints, and the same session served in-process (`local`) for encrypted shares |
| [`duet`](crates/cli) | The command: `share`, `acp`, `join`, `mcp`, `approve`, `install`, `doctor`, `handoff`, `relay`, `replay`, `recordings`, `specialist` |

[docs/design.md](docs/design.md) holds the design, decisions, and open
questions; [AGENTS.md](AGENTS.md) the rules for contributing, human or agent.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`cargo test` includes an end-to-end test (`crates/cli/tests/e2e.rs`) that
runs the real binary as relay, `duet share`, and `duet mcp`, and acts as a
guest over MCP, on localhost only. CI runs all of this on macOS and Linux;
[packaging/README.md](packaging/README.md) covers releases, `install.sh`,
and Homebrew.

`just pr-check <PR>` runs the same checks on this machine, on a pull
request's head commit in a scratch worktree, and posts each result to that
commit as a `local/…` status, so the PR lists them beside its checks. Use it
when GitHub's runners cannot take the job. It refuses a fork's pull request
unless `PR_CHECK_FORKS=1` is set, and never posts logs.

## License

MIT: see [LICENSE](LICENSE).
