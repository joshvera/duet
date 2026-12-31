# Shared threads: background

What [shared threads](threads.md) take from others and under which terms, and what else was
considered.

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
