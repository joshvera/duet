# Shared threads: prototype results

What was tried for [shared threads](threads.md) before any code, and what is still open.

Run on December 30, 2026 with Claude Code 2.1.358 and Codex 0.180.0 on macOS, in
scratch projects. Codex was tested against a mock model, except for reading the
thread. The Claude stop tests used Haiku, mostly in `-p` mode. Most rows are one
or two runs. These are small samples on single versions, so T2 and T3 turn them
into tests that run again on new versions.

| Question | Result |
|---|---|
| Stop a Codex turn in a normal terminal | **Yes.** `turn/interrupt` from a second client took about 40 ms, during a tool and during text |
| The same with `--no-daemon` | **Yes, with Escape** in a Rex pane, about 50 ms, in one run. Not tried in tmux or Herdr |
| Stop Claude Code by hook | **Yes**, for tools in sequence, three issued together, and a foreground subagent. The one running tool finished and no other ran. The three ran one at a time, so several in flight was not tested |
| Stop Claude Code while it writes text | Not by hook: 17 s of text ran to its end. Escape in a Rex pane took about 50 ms, in one run |
| A background subagent | Its report started a turn in the stopped session. That the subagent itself stops at its next tool call was **not seen**: it follows from the documentation and the foreground run |
| Does an old stop reason linger? | **Yes**, in one run: the agent refused its own person's next prompt because of it |
| Do agents call `thread_read`? | In 14 of 15 runs: five different tasks, once each per model. Codex 5 of 5, Claude Sonnet 5 of 5, Haiku 4 of 5. Claude got the notice from the prompt hook. **Codex got it as developer instructions on the command line**, so its hook route is untested |
| Session ids | The same between hooks. `/clear` in Claude Code gives a new id, after `SessionEnd` with reason `clear` |
| Codex hook trust | Asked at start, and readable with `hooks/list` |
| Hook delay | 2.5 ms median, 4 ms at the 95th percentile, for a compiled hook asking a local socket. The same with no socket |

**Reading steers.** In all three runs where an agent was asked to fix a crash and
had read a teammate's note, its fix followed the note. That is the feature, and
the risk in [Trust and security](threads.md#trust-and-security).

## Still open

1. **First: does Claude Code run the prompt hook for a queued message**, and does
   refusing it hold? The documentation implies the first. If it does not run,
   the next tool hook must catch the message instead.
2. A real model's behaviour after a Codex deny, `turn/interrupt` with a dialog
   open, Codex's own queued messages, and the notice through its hook.
3. Whether the new stop reason lets an agent obey its person again, whether
   `/goal` carries on as described, which background tasks report as a prompt,
   and tools that really run in parallel.
4. Session ids across resume, compaction and forks, and whether `duet mcp` finds
   the same id as the hooks.
5. The secret rules on real tool output, not source code.
6. Hook delay with the thread server slow, through the real `duet mcp`.
7. Other versions, Linux, and Codex on Windows.
