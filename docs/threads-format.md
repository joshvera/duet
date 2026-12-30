# Shared thread format

Status: draft, reviewed twice, [open points listed](#for-the-reviewer), nothing implemented.
Date: 2026-12-30. Version 1.

This fixes the bytes behind [shared threads](threads.md): what an entry is, what
is signed, hashed and encrypted, and how keys are made, shared and changed.
Changing any of it after T1 means a new version, so it is reviewed first.
[threads.md](threads.md) says what threads do and why. Where the two differ on
the format, this document wins.

It does not cover the messages between client and server (claims, leases, read
positions, receipts, sync), only the entries and key records they carry.

## In short

- An entry is a **signed header** and a **sealed body**. The header holds the
  hash of the body, so a body can be erased and the log still verifies.
- The server orders entries. Each entry names the newest log hash its author had
  seen, so a server that shows two histories cannot join them again unnoticed.
- Who is a member and which key is current are computed from the log alone, by the
  same rules on the server and every client.
- **There is one owner, the creator, for the life of the thread.** Only the owner
  invites, removes, changes the key or closes.
- **A thread ends at most 30 days after its creation**, in total. The end is signed in
  the first entry, and every client keeps to it by its own clock.
- One fixed set of algorithms per version. Nothing is negotiated.

## Notation

- `‖` joins bytes. Integers are unsigned and big-endian: `u8`, `u16`, `u32`, `u64`.
- `L(p)` is the ASCII text `duet/thread/v1/`, then `p`, then one zero byte. No
  label is a prefix of another. Every hash, signature, derivation and associated
  data that this format defines starts with its own. HPKE uses the labels of RFC 9180
  inside, and ours in its `info`.
- `H(x)` is SHA-256.
- `T` is the thread id, 16 random bytes, written as 32 lowercase hex digits.
- `KDF(ikm, p, c)` is HKDF-SHA256 (RFC 5869) with no salt, input key `ikm`,
  info `L(p) ‖ T ‖ c`, and 32 bytes of output. `KDF48` is the same with 48.
- A **point** is 65 bytes: `0x04`, x, y. It is valid if x and y are both below the
  field prime and it is on the curve. No other form is accepted, compressed ones
  included. Public keys and HPKE's `enc` are points.

## Algorithms

| Use | Algorithm |
|---|---|
| Hash | SHA-256 |
| Signature | ECDSA P-256 with SHA-256, as `r ‖ s`, 64 bytes, nonce from RFC 6979 |
| Bodies, previous key, invite's copy of a key | XChaCha20-Poly1305, 24-byte random nonce, 16-byte tag |
| Wrapping a key to a member | HPKE (RFC 9180), base mode, one message: DHKEM(P-256, HKDF-SHA256) `0x0010`, HKDF-SHA256 `0x0001`, ChaCha20Poly1305 `0x0003` |
| Derivation | HKDF-SHA256 |

**HPKE rather than our own ECDH recipe.** It has the same parts as the recipe
first sketched in threads.md, a published analysis, and published test vectors
for exactly this suite (RFC 9180, A.5).

**Signature bytes identify nothing.** For every ECDSA signature `(r, s)`, anyone
can compute a second valid one, `(r, n - s)`, and `p256` accepts both. So no
hash covers a signature and nothing compares two of them. An entry's identity is
its entry hash.

**Nonces are always fresh random bytes** from the operating system. They are never
a counter and never derived from `n`, since a replica restored from a backup
would repeat them. A resend repeats the stored bytes and does not seal again.

## Entry

```
envelope = header ‖ signature (64) ‖ body length (u32) ‖ sealed body
```

These bytes are stored and forwarded as they are. Nobody re-encodes them.

### Header

| Offset | Size | Field | Meaning |
|---|---|---|---|
| 0 | 1 | `version` | 1 |
| 1 | 1 | `type` | See [Types](#types) |
| 2 | 16 | `thread` | `T` |
| 18 | 2 | `member` | The author. 1 is the owner, 0 is never used |
| 20 | 16 | `producer` | 16 random bytes, one per harness session or script. Names a producer only together with `member` |
| 36 | 8 | `n` | Counts from 1 within the producer, without gaps |
| 44 | 32 | `prev` | Entry hash of this producer's entry `n - 1`, or zeros when `n` is 1 |
| 76 | 8 | `seen_seq` | The newest `seq` the author had applied |
| 84 | 32 | `seen_log` | The log hash at `seen_seq` |
| 116 | 4 | `key` | The number of the key current at `seen_seq` |
| 120 | 8 | `turn` | The turn the author held, or 0 |
| 128 | 2 | `P` | Length of the public part |
| 130 | P | `public` | Fixed layout for each type, not encrypted |
| 130 + P | 32 | `body_hash` | Hash of the sealed body |

**Canonical encoding.** The layout has no optional fields, no alternatives and no
padding, so a header has exactly one encoding. There is no JSON, map or float in
anything signed. An entry is identified by member, producer and `n`.

`seq` is not in the header, because the server assigns it afterwards. The
author's clock is inside the body.

### Hashes and signature

```
sealed body  = nonce (24) ‖ XChaCha20-Poly1305(key, nonce, ad, plaintext)
  key        = KDF(K, "body", u32 key number)      K is that thread key
  ad         = L("body") ‖ header bytes 0 .. 130 + P
body_hash    = H(L("sealed") ‖ sealed body)
entry hash   = H(L("entry") ‖ header)
signature    = ECDSA(author's signing key, entry hash as the digest)
log hash 0   = H(L("log") ‖ T)
log hash s   = H(L("log") ‖ T ‖ u64 s ‖ log hash s-1 ‖ entry hash of s)
```

- Signing `L("entry") ‖ header` with ECDSA-SHA256 is the same operation, and is how
  `p256`'s `Signer` is called.
- An entry without a body has a sealed body of zero length. Its `body_hash` is then
  the constant `H(L("sealed"))`, so "has no body" and "its body was erased" can
  always be told apart. On the wire and in storage, an erased or withheld body is
  sent with a body length of 0.
- The associated data is the whole header except `body_hash`, which cannot be known
  before sealing.

### Types

| Type | Name | Author | Public part | Body |
|---|---|---|---|---|
| `0x01` | content | Any keyed member | Empty | Yes |
| `0x10` | `created` | Owner, as `seq` 1 | signing key 65 ‖ ECDH key 65 ‖ commitment to key 1, 32 ‖ [end](#the-end-of-a-thread) u64, in Unix seconds | Label, owner's name |
| `0x11` | `member_added` | Owner | member u16 ‖ invite's public key 65 | Name |
| `0x12` | `member_key` | The new member | signing key 65 ‖ ECDH key 65 | None |
| `0x13` | `member_removed` | Owner | count u8 ‖ cancelled invites, u16 each ‖ count u8 ‖ removed members, u16 each ‖ key change | None |
| `0x14` | `key_changed` | Owner | key change | None |
| `0x15` | `redacted` | The target's author, or the owner | the target's member u16 ‖ producer 16 ‖ `n` u64 ‖ `body_hash` 32 | None |
| `0x16` | `closed` | Owner | Empty | None |

"Owner" means `member` is 1. No entry gives that right to anyone else or takes it
away.

`prompt`, `reply`, `tool`, `note`, `turn_ended` and `gap` are all type `0x01`. The
kind is inside the body, so the server cannot tell them apart except by size.

### Body

The plaintext is one JSON object in UTF-8 with a `kind`, except in the bodies of
`created` and `member_added`, whose type already says it. It needs no canonical
form, because the signature covers its ciphertext. T1 defines the fields as types
in `duet-protocol`. For the format, only this matters:

- Everything in it is a claim by its author, the clock included.
- It is untrusted text for every reader, also after it verifies.
- Trailing spaces are allowed. Version 1 does not pad, but a later client can hide
  sizes this way and older ones will read it.
- A body that does not open or parse stays in the log and is shown as unreadable.
  The server cannot check this, so it is not a reason to refuse an entry.

## State and checks

The log is applied in `seq` order to this state, which starts empty:

- **members**: each id is `invited` (with the invite's public key), `keyed` (with
  a signing and an ECDH key) or `removed`. Ids are never used again. `created` makes
  member 1 `keyed`, and it stays so.
- **used keys**: every public key in a `created`, `member_added` or `member_key` so far.
- **keys**: the current key number and the commitment to every key so far.
- **producers**: for each pair of member and producer id, its last `n` and entry hash.
- **bodies**: for each entry, its `body_hash` and whether it was redacted.
- **closed**: yes or no.

An entry at position `s` is judged against the state after `s - 1`. **The two lists
below are complete: nothing else makes an entry invalid.** Server and client share one
implementation, because any disagreement would stop a thread for good. No rule asks what
time it is, so [the end of a thread](#the-end-of-a-thread) is not among them.

### Rules for every entry

A **known** type here means one of the eight in [Types](#types), for as long as version 1
lasts. Types `0x02` to `0x0f` are judged by these ten rules alone, for ever, also by a
later duet that knows what they are.

1. The envelope is at most 65,536 bytes and `P` at most 3,785. It parses with nothing
   left over, and `P` is exactly what a known type needs.
2. `version` is 1 and `thread` is `T`.
3. `type` is `created` exactly when `s` is 1.
4. `member` is `keyed`. Two exceptions: `created` is by member 1, and `member_key` is by
   a member who is `invited`.
5. The pair of `member` and `producer` is new, with `n` 1 and `prev` zero, or known, with
   the next `n` and the right `prev`.
6. The signature verifies with the member's signing key. `created` uses the one it
   carries, and `member_key` the invite's.
7. `seen_seq` is from 1 to `s - 1`, or 0 for `created`. `seen_log` is this log's hash there.
8. `key` was the current key number at `seen_seq`. For `created` it is 1.
9. If the thread is closed, the type is `redacted` or `member_removed`.
10. For content, `created` and `member_added`, `body_hash` is not `H(L("sealed"))`. For the
    other known types it is. A body that is **present** matches `body_hash` and is at
    least 40 bytes, and at most 1,064 for `created` and `member_added`.

`turn` is not checked, since only the server could say what it should be.

### Rules by type

- **`created`**: two valid, different points. The end may be any number.
- **`member_added`**: by member 1. The id is the highest given so far plus one. The key is a
  valid point and not a used key. Fewer than 32 members are `keyed` or `invited`.
- **`member_key`**: two valid, different points, neither a used key.
- **`member_removed`**: by member 1. Both lists are strictly ascending and at least one
  is not empty. Everyone in the first is `invited`. Everyone in the second is `keyed`,
  and none is member 1. If the second is not empty, the first names every `invited`
  member. The key change is valid.
- **`key_changed`**: by member 1. The key change is valid.
- **A key change** is valid if the header's `key` is the current number, the members it
  lists are strictly ascending and exactly those `keyed` and not removed by this entry,
  and every `enc` is a valid point.
- **`redacted`**: the target is in the log with this `body_hash`, which is not
  `H(L("sealed"))`, and was not redacted before. The author is the target's member or
  member 1.
- **`closed`**: by member 1.
- **Types `0x02` to `0x0f`**: nothing more.
- **Other unknown types**: see [Versions](#versions-and-compatibility).

### What each side does with them

**The server checks all of it before it stores anything**, and also refuses an entry
that should have a body and comes without one. Its own limits, a thread that has ended,
and types it does not know are further reasons not to store an entry. They never make a
stored one invalid.

So with an honest server nothing can fail on a client. A client that sees an invalid
entry stops applying the log there, stops sending, keeps recording locally, and
tells its person that this server showed an invalid or a second history. It never
skips the entry and goes on, because every later right and key depends on it.

**A missing body is not an invalid entry.** The log goes on, and the body counts as
"withheld by the server" until a `redacted` entry for it arrives.

**On connecting**, each side names its last `seq` and log hash. If the hashes at the lower
of the two differ, there are two histories. If they agree and the server is behind, it
lost its newest entries, for example in a restore. The client stops in both cases and
says which it was. The way on is a new thread. So that a power cut cannot cause this,
the server commits durably before it acknowledges an entry or sends it to anyone.

**Readers are told** what the log shows about timing, in `thread_read`, `watch` and
`status`, because agents act on what they read:

- "m2 had not seen the removal of m3 when writing this", for an entry after a
  `member_removed` whose `seen_seq` is before it.
- "Arrived while m3 was being removed", for an entry by a member that a `member_removed`
  removes, placed between that entry's `seen_seq` and its `seq`.

### Writing entries

These are duties of the writing client. Nobody can check them from the log.

1. `seen_seq`, `seen_log`, `key` and `prev` are read in one database transaction with the
   outbox insert, since several processes share a replica.
2. **Nothing is sent before it is on disk**, with every key it depends on. That holds for
   `created` above all: key 1 is wrapped for nobody.
3. **Once a receipt names a `seq`, nothing more is sealed** until the log is applied up to
   there and has that entry at that place. Otherwise a server could take a member's
   entries and never show them the removal that came before.
   **At most one batch of content is sealed beyond the machine's newest entry in the
   log**, 100 entries or 1 MiB, so a server that sends no receipts gets no more than that.
   Refused entries count, but sealing the same text again does not.
4. **Once the owner's machine has queued a `member_removed` or `key_changed`, it seals no
   other body.** Until that entry is in the log, rule 8 allows only the old key, which the
   removed member holds. The hold is on disk, and ends when the log shows:
   - for a removal, everyone it removes as `removed`, by this entry or another;
   - for a key change, or a removal that only cancels invites, any later key as current.

   **A refusal never ends it.** Only the person can, by giving the removal up.
5. What waits under 3 or 4 stays on the machine unsealed, within the outbox's limits.
6. Each machine writes control entries under a producer of their own, so a refused one
   holds back no content.
7. The clock is read before each entry is sealed and before each is sent. After
   [the end](#the-end-of-a-thread) neither happens.

**A refusal proves nothing.** A refused entry does not use up its `n`, and the next may
take it. But a signed entry can still appear later, since a dishonest server may have
kept it. So a retry has to be safe if both exist: it uses a new thread key, and names
at least every removed member that the refused one named. The owner's machine can open
either, since each key is wrapped for the owner too. A removal that was given up can still
take effect in the same way, and the person is told so.

**Entries sent again.** The same entry hash is answered with `duplicate` and changes
nothing. Above all, the body is not stored again if it was redacted. A different entry
hash for a known member, producer and `n` is refused. A replica restored from a backup
can run into that. The machine then syncs and goes on under a new producer.

Rule 8 catches a client that uses an old key by mistake. An entry queued before its
author saw a change is still valid, under the key of its time. A member who lies
about `seen_seq` can use an old key too, which exposes only what it writes itself.

## Keys

| Key | Made by | Kept |
|---|---|---|
| Signing pair, one per member and thread | That member's machine | Until the local copy is deleted |
| ECDH pair, one per member and thread | The same | The same |
| Thread key `K` 1, 2, 3 ... | The owner's machine, 32 random bytes | By every member |
| Invite secret `S` | The owner's machine, 32 random bytes | In the link. The owner does not keep it, the joiner deletes it once it holds a thread key |

A member is **one machine**. A second machine of the same person is another
member with its own invite. Key pairs are never shared between threads.

From thread key `K` with number `k`:

```
body key       = KDF(K, "body", u32 k)
previous key's = KDF(K, "previous", u32 k)
commitment     = KDF(K, "commit", u32 k)
```

**Why there is a commitment.** XChaCha20-Poly1305 does not commit to its key:
someone can build one ciphertext that opens to two texts under two keys. An
owner who gave two members different keys under one number could show each a
different text with one valid signature. The commitment is in a signed header, so
everyone checks that they hold the same key before using it. A key that does not
match is not used, and the person is told.

### Creating a thread

The owner's machine makes `T`, both its key pairs and key 1, and sends `created`,
signed with the key it carries. Its entry hash is the thread's **root**. Every
right in the thread follows from it.

### Inviting

From the invite secret `S`:

```
admission token = KDF(S, "invite-token", empty)
token hash      = H(L("invite-token-hash") ‖ admission token)
signing key     = KDF48(S, "invite-sign", empty) as an integer, modulo the group order
wrapping key    = KDF(S, "invite-wrap", empty)
```

Reducing 48 bytes leaves no bias that matters and no second case to test. A result of 0
has a chance of 2^-256 and is an error.

The owner sends `member_added` together with one record, and the server stores both in
one transaction or neither. The expiry is never later than the thread's end.

```
invite record = member u16 ‖ token hash (32) ‖ expiry u64, in Unix seconds
              ‖ key number u32 ‖ sealed key (72)
sealed key    = nonce (24) ‖ XChaCha20-Poly1305(wrapping key, nonce, ad, K)
  ad          = L("invite-wrap") ‖ T ‖ u16 member ‖ u32 key number
```

**This record is not an entry**, because an entry's header lasts as long as the
thread, and this copy of the key must be deleted. It is not signed either. A server
that changes it gains nothing: the joiner checks the key against its commitment.

The link is `duet+thread://<server>/<T>?owner=<root>#<S>`, with the root and `S` in
base64url without padding. `<server>` is `host` or `host:port`, always `https`
except on loopback. Version 1 has no other way to reach a server. No entry names it.

### Joining

Reading takes joining. The admission token alone never gives the key or a body, so a
stolen link cannot be used without leaving a `member_key`.

1. The joiner connects with the admission token and says which address it dialled. A
   server that was not started with that name refuses here, before the invite is used
   up. Otherwise it returns the log so far **without bodies**, and does not send later
   entries. The token is good for this and for one `member_key`.
2. The joiner checks that the hash of entry 1 is the root in the link, and that the
   thread has not ended. It then applies the log. It finds the member that is `invited`
   with its own invite public key.
3. It makes its two key pairs, writes them, the invite secret and the signed `member_key`
   to disk, and then sends that entry, signed by the invite key. `key` is a number that it
   reads from the log, so it does not need the key itself.
4. The server accepts one `member_key` per member, and in the same transaction ends the
   admission token. From then on the member proves itself with its new signing key, and
   **only that key is given the record** and the bodies.
5. The member opens the record, checks the key against the commitment with that number,
   writes it to disk, erases the invite secret and confirms. The server then deletes the
   record, or at the first key change after the join if that comes sooner, since that one
   is wrapped for the member.
6. When the owner's machine next syncs, it checks `member_key`, shows its person
   the fingerprint, and appends `key_changed`, in case the invite had leaked.

After a crash or a lost receipt the joiner sends the same `member_key` again, never new
keys. If the token no longer works, it tries its signing key. If that is not known
either, someone else used the invite: "already used, tell the owner".

A joiner whose invite holds the current key reads and writes at once, whether or not
the owner is ever online again. One whose invite has an older key reads up to the
change and waits for step 6. Rule 8 stops it from writing content until then, since it
lacks the current key.

A closed or full thread takes no `member_key`, so nobody new can read it.

**Deleting an invite record**, or the joiner's copy of the secret, follows the same
procedure as [erasing a body](#redaction), raw files included. With a leaked link, a
leftover copy opens the history.

**Fingerprint**, to compare over another channel. It covers both keys, because
the ECDH key is the one that receives thread keys:

```
H(L("fingerprint") ‖ T ‖ u16 member ‖ signing key ‖ ECDH key)
```

People are shown its first 16 bytes, as eight groups of four lowercase hex digits, and
never less. It is the only defence against a leaked link together with a dishonest server.

**No proof that the joiner holds its private keys** is asked for. Someone who sends another
person's public keys gains nothing: every signature covers the author's member id, every
wrap names the member in its `info`, and they could neither sign nor open anything
themselves. A key already used in the thread is refused all the same.

**Access token.** A member asks for one by signing, with ECDSA-SHA256:

```
L("challenge") ‖ T ‖ u16 member ‖ u16 length ‖ server ‖ nonce (32)
```

`server` is the address the client dialled, in ASCII, as `host:port` with the host in
lowercase and the port always written. The server compares it with the names it was
started with, never with a header of the request, so another server cannot pass its
challenge on. It picks the nonce at random for each attempt and accepts it once.

### Changing the key

The new key's number is the header's `key` plus one.

```
key change = commitment to the new key (32)
           ‖ previous key: nonce (24) ‖ ciphertext (48)
           ‖ count u8
           ‖ for each member, ascending: member u16 ‖ enc (65) ‖ ciphertext (48)

previous key: XChaCha20-Poly1305 under KDF(new K, "previous", u32 new number)
  ad         = L("previous") ‖ T ‖ u32 new number
each member: HPKE to that member's ECDH key, plaintext the new K, aad empty
  info       = L("wrap") ‖ T ‖ u32 new number ‖ u16 member
```

[The rules](#rules-by-type) say when it is valid. If someone joined in the meantime, the
list is wrong and the change is refused. The owner's machine syncs and tries again with
a new key. HPKE in base mode does not say who sent the key. The owner's signature over
the whole header does.

A member opens its copy, checks the commitment, then follows "previous key" back
to key 1, checking each. One that cannot open its copy stops recording and says so.

The owner's machine changes the key at its next sync whenever a `member_key` is
newer than the last change. It does so before it sends `closed`, and never after, when
a `key_changed` can only be refused.

### Removing a member

`member_removed` **carries the key change itself**. As two entries, a dishonest server
could deliver the removal and hold back the new key, or the other way round.

It has two lists: **cancelled invites** and **removed members**. The server refuses
everyone in either from then on, and deletes the records of the cancelled invites.

- Removing a member cancels every open invite too, since each could open the old key.
- An invite that is cancelled, or found expired and unused when the owner's machine
  syncs, goes in the first list. An expiry that only the server knows of does not
  bind a dishonest one. The key changes here too, for the same reason.
- **Someone who joins at that moment is not thrown out.** They are `keyed` and no longer
  `invited`, so the entry is refused. The owner's machine syncs, sends the removal again
  at once without that person, and asks its own person only about them. The removal does
  not wait for the answer, and [the hold](#writing-entries) lasts until it is in the log.
  If the entry named nobody else, the key change that the join calls for takes its place.
  Each invite can cause this only once.

### When the owner is gone

There is no backup owner and no way to hand the role over. The owner is gone when their
machine, or its signing key, is lost for good. Then, until the thread ends:

- Every keyed member still reads and writes, and redacts their own entries. An invite
  that is still open and holds the current key still works.
- Nobody can invite, remove, change the key, close, or redact someone else's entry.
  The owner cannot come back either, since that would take an invite.
- **The current key stays the current key.** A machine that was stolen, a member who
  should be removed, or an invite that leaked cannot be shut out by any entry, and
  step 6 of joining never happens. Only [the end](#the-end-of-a-thread) limits that.

So the others start a new thread, at once if anything leaked. No client treats a long
silence as the owner being gone, because a server that withholds entries looks the same.

## The end of a thread

`created` carries the **end**: the owner's clock at creation plus the chosen life, at most
30 days. It is the total life, however busy the thread is. The link pins `created`, so
nobody can move the end later, the owner included. To go on, people start a new thread,
with new keys and invites.

For each side, the server too, a thread has ended at the **earlier** of two times, both by
its own clock: the signed end, and 30 days after it first stored `created`. The second
holds when the signed number is wrong or far too large. Any number is valid there, so it
is compared as a `u64` before it is converted to anything else.

- **The server** then refuses every entry and connection for the thread, and deletes it
  with its invite records. It refuses to create a thread whose end has
  passed, or is more than 31 days ahead. The extra day is for clocks that differ.
- **Every client** then seals, sends and fetches nothing more for it, claims no turn, and
  does not join it, whatever the server says. It tells its person. Entries that were still
  waiting are never sent. The local copy stays readable.

**This is not a rule for entries.** Clocks differ. If each side judged entries by its
own, one could refuse what another accepts, and the thread would stop for good. An entry
in the log is judged by [the rules](#state-and-checks) alone, whenever it arrived. A
clock decides only what its own machine does.

**What it limits.** The clients' part is what holds against a dishonest server. Even with
the owner gone, a removal withheld or an invite leaked, no client with a right clock seals
anything for that thread after the end. What it does not do:

- What was sealed before the end stays readable to whoever has the key and the data.
- A machine whose clock is behind goes on for that much longer.
- If the owner's clock was far ahead **and** the server is dishonest, someone who joined
  late can go past 30 days in total, but not past 30 days after joining.
- After the end, no redaction reaches other machines. Their copies stay until each person
  deletes their own.

**An idle limit is separate.** A server may delete a thread sooner, after some days without
an entry. That is its own setting. It is not signed, no client relies on it, and it never
makes a thread last longer.

## Redaction

`redacted` names its target by member, producer, `n` and `body_hash`, never by `seq`,
which is the server's word.

The server and every replica that applies it erase the **whole sealed body, its
nonce included**, and every readable copy, in the outbox as well. The header and
signature stay, so the log still verifies. A body that arrives later for this entry is
not stored. SQLite keeps deleted content in free pages and in its write-ahead log, so
erasing includes `secure_delete` and a truncating checkpoint, as in
[threads.md](threads.md#consent-and-secrets), and a test that searches the raw files.

**The nonce must go too, and must not be logged anywhere.** `body_hash` stays for
good. If the nonce stayed as well, any member could guess a short secret, seal
the guess with the thread key and that nonce, and compare hashes. With 24 random
bytes gone, the hash says nothing about the text, as long as every copy of the
nonce is gone.

What still shows: who wrote it, when it arrived, its type, and the size to anyone
who saw it. What cannot be undone: a copy someone already made. Rotate the secret.

## What each party can do

### The server sees

Not the text, names, labels, or what a content entry is. It does see:

- addresses, times, and the exact size of each entry;
- every header field: member and producer ids, `n`, type, turn and key numbers, and how
  much of the log an author had seen when writing;
- the thread's end, all public keys, who was invited, joined and removed and when, and
  which entry a redaction names;
- the turn holder, read positions, creation tokens' names, and the hash of each
  admission token, then the token itself when it is used.

### A dishonest server

| It can | What limits it |
|---|---|
| Withhold the newest entries, from everyone or from some. A removal, key change or redaction is then late | Nothing inside the format. Members who have not seen a removal go on writing under the old key. [Writing](#writing-entries), 3, limits it to one batch from each member: to go on, a member must be shown its own entry in the log, and with it the removal before it. Otherwise it sees an outage. Others see that it "had not seen the removal" |
| Show members different histories | The two can never be joined: an entry whose author had seen past the split fails rule 7 on the other side. A server that keeps the sides apart for good looks like silence. Only comparing log hashes over another channel shows it, so `duet thread status` prints the log hash, at any `seq` two people agree on |
| Choose the order of entries by different authors | Not before something the author had seen, and not within one producer |
| Say an entry was refused when it was not | Nothing. If the author then signs another with the same `n`, both are valid, and each can be shown to a different side. That is two histories, as above |
| Drop bodies | Shown as "withheld" |
| Keep what it was told to delete | Nothing. Erasure relies on an honest server |
| **Move or end turns, mark entries `late`, and invent read positions** | Nothing. These are its word and are not signed. It can stop any agent's turn, as a teammate can |
| Keep a thread open after its end | Clients stop by their own clocks, and nothing new is sealed |
| Refuse service or lose the thread | Each replica has a full copy |

It cannot read a body, write or change an entry, add a member, use an entry in
another thread, or point a redaction elsewhere. The exceptions need
[a leaked invite](#a-leaked-invite) or a member who helps it.

A server restored from an old backup has lost entries that its clients have. They stop
too, and say so. That is intended, and the way on is a new thread.

### A removed member

- **Alone**: keeps all it had, and gets nothing more from an honest server.
- **With the server's data**: also reads entries sealed under keys it had. That
  includes ones queued by machines that had not yet seen the removal, however late
  they arrive. Nothing sealed under a later key.
- **With a dishonest server**: can also have its own entries placed just before the
  removal, but only after the `seen_seq` that the removal names, and only for
  readers who have not applied the removal yet. Those entries are marked "arrived while
  m3 was being removed". And as above, the removal can be hidden from some members.
- It cannot sign as anyone else. Knowing a thread key is never enough to write.

### A leaked invite

| | Honest server | Dishonest server, or its data was copied in time |
|---|---|---|
| Not used yet | Whoever comes first joins as that member, and reads everything until removed. The owner is shown the join, and the real person is told "already used". Without joining, only headers can be read | The same, and the history opens without joining, which nobody can see |
| Used | Nothing. The record goes only to the member who joined, and is then deleted | Opens everything up to that key change, and entries queued before their author saw it |
| Expired or cancelled | Nothing | As if used, up to the key change that the removal brings |

"Up to the key change" means up to [the end](#the-end-of-a-thread) **if the owner is
gone**, so at most 30 days from the thread's creation. With a dishonest server, an invite
that nobody used can then also still be joined with after its 24 hours, because only the
owner's removal ends it in the log. After the end, no client would show or send that new
member anything.

With the link **and** a dishonest server, an attacker can also show the owner a
`member_key` of its own in place of the real one, and be given the next keys. The
real joiner is then on a second history and nothing it writes reaches the owner.
Comparing the fingerprint finds this. Nothing else does for certain.

### Others

- **A stolen machine** gives its member's keys, every thread key so far, and the
  plaintext replica. The owner removes the member. Earlier text stays exposed.
- **The owner's machine, stolen**, gives control of the thread. Nobody can take that
  back. Start a new thread.
- **No forward secrecy**: any current thread key opens all earlier ones.
- **P-256 is not post-quantum.** The server's stored key changes could be opened
  later by a quantum computer, unlike Sheprd tunnels, which add ML-KEM.

## Limits

The format's caps are part of version 1 and [its rules](#rules-for-every-entry), and every
reader must refuse more. The server's are the starting values of
[threads.md](threads.md#limits), can be tuned, and never make a log invalid.

| What | Format | Server |
|---|---|---|
| Envelope | 65,536 bytes | Same |
| Content plaintext | 65,266 bytes, which is the envelope less 230 for header, signature and length and 40 for nonce and tag | Same |
| Body plaintext of `created` and `member_added` | 1,024 bytes | Same |
| Members keyed or invited at once | 32 | 8 |
| Public part | 3,785 bytes, a key change for 32 | 1,025, for 8 |
| Member ids ever given | 65,535 | |
| Life of a thread | 30 days, [kept by each side](#the-end-of-a-thread) and not a rule for entries | Same, and its idle limit |
| Entries, size, rates | | See threads.md |

Sizes without the body: content 230 bytes, `redacted` 288, `member_key` 360,
`member_added` 297, `created` 400, `key_changed` 335 plus 115 for each member, and
`member_removed` 337 plus 2 for each one named and 115 for each one left.

**Space kept back must be split.** Redactions are open to every member, so one could
fill a shared reserve and leave the owner unable to remove them. The part for
`member_removed`, `key_changed` and `closed` is separate from the part for
`redacted`.

A length is checked against its cap before anything is allocated.

## Versions and compatibility

- The version byte fixes every layout, label, algorithm and rule in this document. New
  types may be added within version 1, under the two rules for unknown types
  below. Nothing that exists changes without version 2. A thread keeps the
  version of its `created` entry for life. The link pins that entry, so a server
  cannot talk anyone down to an older version. Version 2 would mean new threads.
- Client and server exchange the versions they support before anything else and refuse
  with a message that names the side to update. There is no plaintext fallback.
- **Unknown kind in a body**: kept, and shown as "needs a newer duet".
- **Unknown type `0x02` to `0x0f`**: the same. These can never carry rights or keys. Only
  the ten rules apply, with any `P` within the cap, and with or without a body. A later
  duet that knows the type shows one it cannot use as unreadable, and never refuses it.
- **Unknown type `0x10` or above, or `0x00`**: the client stops there and asks for a
  newer duet. It may change members or keys, so skipping it is unsafe. The entry must
  pass rules 1 to 8 first. If it does not, it is invalid, or a server alone could tell
  people to update.
- The server refuses types it does not know, so it is updated first.
- Local database layout is separate and has its own version.

## Crates

None is added yet. Features were read in the published sources, whose checksums match
`Cargo.lock` or the crates.io index, and the set below was built together once, for the
first draft of the [test vectors](#test-vectors).

| Crate | For | State |
|---|---|---|
| `p256` 0.14.0, `ecdsa` | Signatures | In the workspace with that feature. `Signer` uses RFC 6979. No independent audit, by its README |
| `ecdsa` 0.17.1 or later | Behind `p256` | **`Cargo.lock` has 0.17.0, which is withdrawn.** Update it before T1 |
| `sha2` 0.11, `getrandom` 0.4, `secrecy` 0.10 | Hashes, randomness, secrets in memory | In the workspace |
| `hkdf` 0.13.0 | Derivation | New to the workspace, already in `Cargo.lock` through `sheprd-tunnel` |
| `chacha20poly1305` 0.11.0, `alloc`, `zeroize`, no defaults | XChaCha20-Poly1305 | New. `Cargo.lock` has only 0.10.1, through `snow`. One audit by NCC Group, by its README, of an earlier release |
| `hpke` 0.15.3, `alloc`, `getrandom`, `nistp`, `chacha`, no defaults | Wrapping keys | New. Uses the same `p256`, `hkdf` and `chacha20poly1305` lines. `nistp` also builds `p384` and `p521`, so lock `p521` 0.14.1 or later. No paid audit; its README cites a review of 0.8 by Cloudflare |

- [RUSTSEC-2026-0662](https://rustsec.org/advisories/RUSTSEC-2026-0662.html) is why. With
  `ecdsa` 0.17.0, **P-521** signing of long digests can leak the key. P-256 with SHA-256
  is not affected, and nothing here signs with P-521.
- `VerifyingKey::from_sec1_bytes` accepts compressed points. Check for 65 bytes and
  `0x04` first. `hpke` refuses them already.
- `p256`'s `ecdh` feature is not needed directly, as `hpke` turns it on itself.
- If `hpke` is not wanted, the same bytes can be made with `p256/ecdh`, `hkdf` and
  `chacha20poly1305`, against RFC 9180's vectors.
- The server checks signatures too, so parsing, the state and the checks belong
  below both CLI and relay, in `duet-protocol`. That adds `p256` there. Sealing and
  private keys stay in the CLI.

## Test vectors

Made with a Python program that uses only its standard library and was first checked
against RFC 6979 A.2.5, RFC 5869 A.1, RFC 9180 A.5.1 and the XChaCha draft's A.3.1.
Every value was then recomputed with the OpenSSL 4.1 command line and was equal, and
OpenSSL opened the three HPKE wraps. The crates above did the same for the first draft.
**They have not been run on these vectors since the bytes changed**, which T1 does first.

They show that the text is complete and consistent, not that the design is sound. They
change if a review changes the format.

Every secret and random value is `H("duet thread test vector: " ‖ name)`, cut to its size
from the front. **Never use them.** The names are the ones printed below, and also:

- `producer 1` for control entries of member 1, `producer 2` for those of member 2, and
  `producer 3` for the note;
- `nonce created`, `nonce member_added` and `nonce content` for the three bodies,
  `nonce invite` for the sealed key, and `nonce previous 2` and `nonce previous 3`;
- `ephemeral key 2 member 1`, `ephemeral key 2 member 2` and `ephemeral key 3 member 1`,
  used directly as HPKE's private key `skE`.

The end in entry 1 is 1800000000, which is 2027-01-15 08:00 UTC.

```
thread id
  67d8d1db397865fe54be157a34e0d7e8
thread key 1
  bffed119edee83b43a845ce5772d89c91f721c26dfa04f9c1a308dae93803d02
thread key 2
  16149e000d8b238e7ddadfb29cd6ebdbddf86f7e34e37e4f370be2b5c43f46ec
thread key 3
  9102d15e46c69a5c0befcd654cbf92780f5ab7671b9528cf220e2c805792d3ea
invite secret
  0de504d7eeec832a125a527600121c0d9cf7ab562b0989af347ad479fe8064f3
member 1 signing key
  3ce14bce783caddde2e81893fdf0358ebb63d9093b278116552a4b8f4c7bddbb
member 1 ecdh key
  42b0f09d8d53a74cda5fafce54f49b9a76bff362ade92e6a8f8fe6a4a44e7c60
member 2 signing key
  e7c41190cc9ef076d7c126deb8bb4957ea6b5b4c991ad33b97a04e17ab49a400
member 2 ecdh key
  e91d179b464a3f90d314d2a70429222c0c9c4185190ed1858ffcbabe59c4ae8d
H(L("sealed")), the body hash of an entry without a body
  0d2dd2c6b57d717ce4df8937c2f7f3c731bfddbe54e44e83177cb0aa813a29a2
admission token
  2600056012901257a8e652e907865aabd43a9ec96d08b2507a4262ed9109733c
token hash
  906001ca9851fe6cb8cff8d5afcbc9972b71053c97716dccc131a970e83dc5d9
invite signing key
  01319f805d03d0d662728533059116bdfa9778ee419aa3da409a8954b278be15
invite wrapping key
  7fe8487ef7bd545a0f2690757fb075dac5adfa68f4d2056d157661ad0997944c
sealed key in the invite record, for member 2 and key 1
  f8765f06345f7a421826f76c882d3d1401c8e7d645b116da752b6fde8bd7e19943af20e01add
  d584171ea91cd0514617adb0c1404d6170c8e187d444a091009d15a43deb9f93ed63
body key 1
  17b91381c82aa9d00a75a85b2ff97ed26129518eb14a3ce80afe1773ab5af11d
body key 2
  62ac648aabc0f04d0b7263eb4cee1f00b13e8a076a19c2eeda73588dee09de53
key that seals the previous key, in key 2
  7c6249d9a9109b516800b0177c1a50d0a7998eda98af28c1f3417c02f107b227
key that seals the previous key, in key 3
  0c1b9c8dabea4bcd8b9d54bb39a2ce215be16acea78c62881f81324de62deb80
commitment to key 1
  13e6820c10aaf3358f8ba41f21b506efbed27736ddae33133ace7d4e8e5793f9
commitment to key 2
  a7a8c43d0d519f2c737357fe973734f876857abda11c0488711b37f2346c0dd1
commitment to key 3
  5f466ad3fe7674d73101ab6003fbb706ff271f2236daffb5a010d2b754675413
fingerprint of member 2
  e56c6d057e1bb28cd1cfb431019e3a1bc83f6fba7560d4f38c4959ec932571a1
the same, as shown to a person
  e56c 6d05 7e1b b28c d1cf b431 019e 3a1b
challenge nonce
  567ced4af000bba9cce20d74f9a69e4efb20046b99248e4d0eda44648e89d4f6
its signature by member 2, for threads.example:443
  b681ba734698e09cc6b103a9bc75d61246399ca8c354b3493613626aa5933451e09561a7440a
  ef32cd0f7d27dce544362e8c30122a055e44aab4f8a63fb6e65f
log hash 0
  d3dc74755bb1ff355cff2d9bfd15d477ab68fb7c3baf890f9581dcd9b527f420
```

Seven entries follow. The author of each had seen all before it, and `turn` is 0.

```
entry 1: created, by member 1
 plaintext
  {"label":"demo","name":"Bob"}
 header
  011067d8d1db397865fe54be157a34e0d7e80001059b793188d1b89c0f29012f6edeaaf00000
  0000000000010000000000000000000000000000000000000000000000000000000000000000
  0000000000000000d3dc74755bb1ff355cff2d9bfd15d477ab68fb7c3baf890f9581dcd9b527
  f42000000001000000000000000000aa04579b08ad4cde394ec7d946773b3e18f0983a217268
  56fd2ee905c631b74f38e0cf9a705bd47ef3d99c059cac9641f586b2b79ceab66af225fcd335
  8602ed91c10485851ad5c421f812be22ff53c0da309cb7142e81fa329614e74e9c0b6a5c808e
  4fc7c26f15555e825f75b6e3cd0b8f4234ae48fb7dcd02700d0a81c583c018f713e6820c10aa
  f3358f8ba41f21b506efbed27736ddae33133ace7d4e8e5793f9000000006b49d200fb3a19d4
  2f70e8b61050eebd7d6cae614100907a3cb6567d6e9ea3083c9a7f3a
 signature
  d3572dbd171b634a6869a8abe9f59949072d053dc452d41f6890d0c8ff4c0850075851f0c16e
  be67db6a3754416741f4735e2b86bc6a7827ce7e87f47d36cf5b
 sealed body
  7aa21444211f5ad5726c78f89aee27b4c8ebf87029571061857a269686d22a4c23267652180a
  223a9ebf7af83d982abbba0f3135b33f0cf0b44743cd8d9959dff9bc863c62
 entry hash
  4a3831e63f81d71e562c9c76adbbc3591606ee95576a874ae9de7707dd73f77d
 log hash
  5147d1da0c0b08daeaad7430c90293db2be2bf2eb02dceb49db9c30459ad5bd9
entry 2: member_added, member 2, by member 1
 plaintext
  {"name":"Alice"}
 header
  011167d8d1db397865fe54be157a34e0d7e80001059b793188d1b89c0f29012f6edeaaf00000
  0000000000024a3831e63f81d71e562c9c76adbbc3591606ee95576a874ae9de7707dd73f77d
  00000000000000015147d1da0c0b08daeaad7430c90293db2be2bf2eb02dceb49db9c30459ad
  5bd90000000100000000000000000043000204104d16dd6b729227cdacb5d0b43772170057a8
  cd2c142138035608659476d84ead17b3f5a87096e80a3696533e65344612ac88fa14a6c66889
  2deb9102638dce54b95e2e2a16dc63365ec4c4568683d4ad3658696d0b4824619a6e8328f929
  a7
 signature
  9ce2bb67787965f0dfdc50e82de54a50013170248d40a8f7f656af99df5571055b579e640b82
  ec2f94612e4e41e525b869bbb73bd3c7b2275e3b407398db7b72
 sealed body
  61a33cbe6a8bfc588d2f044bac4c7fb9a5d6d7703c2cbb87dd0596fe00a9d84638bb374c63a9
  c801c7c31df0dfd23d59e373b35eab39b565
 entry hash
  de1409cef5ba633512be44a6eb7169d6f4abd4ef6391fed6f242d54a4763b2c4
 log hash
  a7ae257f65aeac19d3ba4a355e4d3e5cabe23715d3c41a6222686b0c761d0636
entry 3: member_key, by member 2
 header
  011267d8d1db397865fe54be157a34e0d7e800024f2a6ad5722c486d3f2b7ef13d606e950000
  0000000000010000000000000000000000000000000000000000000000000000000000000000
  0000000000000002a7ae257f65aeac19d3ba4a355e4d3e5cabe23715d3c41a6222686b0c761d
  06360000000100000000000000000082045275c763454b87a8434eb31d5c588d76ab45d408ec
  09c7e708331673d577ea59c68697536273554edba051e366bed1c81e7c5000d7a0fb3578e174
  c24cd75ada0405a699013ef50ca4f1dde4322bd465b5d6a846696ee49eee8fae113c87513eff
  caabb87b06387a01da1aff7008255b33dbd3c25767e28e2d6802a27a33449e800d2dd2c6b57d
  717ce4df8937c2f7f3c731bfddbe54e44e83177cb0aa813a29a2
 signature
  831dfdd907666f84f4f981395318c86692982a9c177374a6cd939036d7d34e22143b63880ace
  cb2a7815180ac84fdb9682a7400252d077497767dc03bfe902f8
 entry hash
  14a5b00693f962244585bd7832115c5934044f3cc924b6fc7d1ad6190e3b694d
 log hash
  094e3d48bc03bf6015d3c363f11bee081422477d7b61420464bddf31b58189f0
entry 4: key_changed, to key 2, for members 1 and 2
 header
  011467d8d1db397865fe54be157a34e0d7e80001059b793188d1b89c0f29012f6edeaaf00000
  000000000003de1409cef5ba633512be44a6eb7169d6f4abd4ef6391fed6f242d54a4763b2c4
  0000000000000003094e3d48bc03bf6015d3c363f11bee081422477d7b61420464bddf31b581
  89f0000000010000000000000000014fa7a8c43d0d519f2c737357fe973734f876857abda11c
  0488711b37f2346c0dd19dd2e23ff3899489e429fa76bd87bec5a5f9e5c9b2d4446fef16efce
  584784ed173357a4dc7b9b415c4c2ffd4a53121dc79bfa50b01393248e6d050d4186c8d6c607
  67ee119b2ba302000104ccfc6c97f1864b831f48198cca6b49195161de829eb1b85b9e6d986a
  baeff9648a87119af57de78df899cf33fa59e24008aa90b9812c2ca7715607be8fc4b62fabad
  2caf1141412737e3449de2d5896f7afcb1b7b4ce01a91610fe94de9c68fca4751bd32d2faacd
  e7c96b5648d5584800020479de911268f4569f9777f8c74546f1ced37ccd7c1981018c3fc357
  c78c7c7be8677e8e7509f17a05e92d125ac1eceb3ae3c6305082c8af8b5cd5527a31c17233f8
  cfffaa4988404f68b285046eb175d369335173099caf6725276c1d6732f6f4788e42533fa7dd
  cf2178ce2edffe53620d2dd2c6b57d717ce4df8937c2f7f3c731bfddbe54e44e83177cb0aa81
  3a29a2
 signature
  0110a339d479140f06ef1994cf5867c69e915df19bf5bb54924a41a369880c56dd7d5c048c9d
  a03ead297ed6cdd746fca7493ca39836decf39a10126e8f36b09
 entry hash
  4cb0329c48abca92877e5106ce6200ebfa3c0676e596d1151e6b1e3b9c703cf0
 log hash
  1e3a9e8fac0716ebe5b81082800576dd0437ee5eb03791fa2a853b68d5ef5f93
entry 5: content, a note by member 2, under key 2
 plaintext
  {"kind":"note","text":"parse.rs is fixed"}
 header
  010167d8d1db397865fe54be157a34e0d7e80002881c6bd5ddd606ed9d9beae16199c7000000
  0000000000010000000000000000000000000000000000000000000000000000000000000000
  00000000000000041e3a9e8fac0716ebe5b81082800576dd0437ee5eb03791fa2a853b68d5ef
  5f930000000200000000000000000000eba226f8fe78f9e27ada57201c4ee4725aa12a1f129c
  97079f9a3a13836c0ba4
 signature
  e7da7ddd05dd490f7b64662b3759b2abb71046252ba9e67f6ff36a91d95ce97f9f43019a49ce
  083314126ee58a9c7fb5baf50452ed0ed5615b60cafb56ad335a
 sealed body
  2053acea575d9bc0ff32f13b3f5ddef5864e4057422563411453108b718071542b398df74a97
  a7e9732e86ea2dbf840f8347db1e56aeabc6c1aab578e0ee37704771beb57d381998c40713c4
  703a566ed7c1
 entry hash
  3ad6f2a329642bbdd015ff50c95d034b3a9c70a5710f00e98d1aa027c5a97f56
 log hash
  61a87f1d37828fa6d1f4ada8c83141a37a2cba026a16da546aafd380fac532ba
entry 6: redacted, entry 5, by member 2
 header
  011567d8d1db397865fe54be157a34e0d7e800024f2a6ad5722c486d3f2b7ef13d606e950000
  00000000000214a5b00693f962244585bd7832115c5934044f3cc924b6fc7d1ad6190e3b694d
  000000000000000561a87f1d37828fa6d1f4ada8c83141a37a2cba026a16da546aafd380fac5
  32ba000000020000000000000000003a0002881c6bd5ddd606ed9d9beae16199c70000000000
  00000001eba226f8fe78f9e27ada57201c4ee4725aa12a1f129c97079f9a3a13836c0ba40d2d
  d2c6b57d717ce4df8937c2f7f3c731bfddbe54e44e83177cb0aa813a29a2
 signature
  d3f0bcc7f9470ddf99cefa4582700c1da81249829314a9ee4bfb8f921726028184166a182462
  69732a017e8feed56c01235006802060b7582b6ebee76ee372fa
 entry hash
  491d458d02d8abc07702275b982d130fde663da3313b8725be5073075a3f6d1f
 log hash
  46d51daf20468291373dc933fababd992279c8efff50fcb65a11dbfbf23a66d9
entry 7: member_removed, member 2, no invites, to key 3 for member 1
 header
  011367d8d1db397865fe54be157a34e0d7e80001059b793188d1b89c0f29012f6edeaaf00000
  0000000000044cb0329c48abca92877e5106ce6200ebfa3c0676e596d1151e6b1e3b9c703cf0
  000000000000000646d51daf20468291373dc933fababd992279c8efff50fcb65a11dbfbf23a
  66d900000002000000000000000000e0000100025f466ad3fe7674d73101ab6003fbb706ff27
  1f2236daffb5a010d2b754675413909c19cc3b8550e4eade5098843eacd950dbba2192b1b47b
  2d58f8531179156f5427b99fd8b5d23f7e11301c6bc21dd4d537775c0522a6690d9e0aa349e9
  d93fcea46f0af3b70346010001041e4eeccd2bebb51457d854dd66b7024bc8a960b2c53200e4
  a1d02666ec3895c2e4b45b245f300553513ab09f3072f0560c295cdb8d0b9073437b350cc83e
  a36e319cbf64d303799b37906ca5c59d7f1e41b38731b5f54fcb78567e52122918e16c36245e
  8f58320c5c8cb690e2fd7cf90d2dd2c6b57d717ce4df8937c2f7f3c731bfddbe54e44e83177c
  b0aa813a29a2
 signature
  becc34a7551b50c74985e8761883aef0190f54b8ff4f3dec6b78299e173c9227fe0fb45ada9d
  6b1404217662870d1ce18ccb79b1136ea43dd6b9e06a20b6e83d
 entry hash
  b9f8ab1c798a568f73bf4d074d90051b5961ee762e6ff2c3ec8e261361a9330c
 log hash
  319d0ac989b5f00fa01057bea6094f8a295b834b2d550c30fce73ab7ee53a997
```

**T1 must add**, with the real types: `closed`, the owner's redaction of someone else's
entry, an entry sent after a key change that its author had not seen, a member who goes
on writing with no owner, and an invite cancelled while another member stays.

And for **every numbered rule and every condition of a type**, an entry that breaks only
that one and is refused by server and client alike. Among them:

- points: compressed, off the curve, a coordinate at or above the prime, also in `enc`;
- one byte too many, `P` one over the cap, a present body of 39 bytes, content with the
  hash of no body;
- `seen_seq` 0 after entry 1, a wrong `seen_log`, unknown type `0x02` after `closed`;
- a second `member_key`, a used key, a skipped or repeated member id;
- lists with a duplicate, out of order, too short or too long; a removal of id 0, of an
  id never given or already removed, of member 1, or one that leaves an invite open; a
  cancelled invite that has just joined;
- each owner-only type by another member, and a key change that missed a join.

And cases that must **not** be refused: a body withheld without a redaction, two members
with the same producer id, the other valid `s`, which is the same entry, and an unknown
`0x02` entry with a body, without one, and then the redaction of the one with a body. A
resend after a redaction is answered `duplicate` and leaves no body behind. A key that
does not match its commitment is not used, though its entry is valid.

And for **the end**, with a clock the test controls: a client seals, sends, fetches, claims
and joins one second before it and not at it, with a server that carries on regardless. An
entry that arrived after it is still valid. An end of 0, of 2^64 - 1, and one 60 days ahead
are valid entries, though the server creates no thread with them. A client that meets one
of the last two stops 30 days after it stored `created`.

And for **what the log cannot show**, where a mistake is silent because every entry stays
valid:

- With the admission token alone, the server gives no body, no invite record and no later
  entry. The record goes to the new signing key and to no other member. A wrong server
  name is refused with the invite still unused.
- After a crash between the accepted `member_key` and the opened record, the joiner
  carries on without the link.
- A server gives receipts and hides a removal: the client seals nothing more. A server
  gives no receipts, or refuses everything: the client stops after one batch.
- The owner's machine seals no body while a removal is pending, after it is refused, and
  after a restart in either state. If the refusal came from someone joining, the removal is
  sent again without them and without waiting for an answer, and the hold ends when it
  is in the log.

## For the reviewer

Two independent reviews shaped this text. The second found no new attack on the format and
asked for corrections to the redaction rule, the hold after a refused removal and T1's
tests. Those are in, and have not been reviewed again. A human cryptographer should still
look at these, hardest first:

1. **[Joining](#joining)**, as rewritten: the admission token gives headers,
   `member_key` is sent before the thread key is seen, and the record goes to the new
   signing key only.
2. **[The rules](#state-and-checks).** Are they complete, and can two readers still
   disagree? Are they enough when the server is dishonest and helped by a removed member
   or a leaked invite?
3. **[The duties when writing](#writing-entries).** They limit late removals and are the
   only protection that cannot be checked from the log.
4. **Redaction.** Does a kept header with `body_hash` hide the erased text from someone who
   has the thread key, with ChaCha20 and SHA-256 taken together?
5. **The combination**: HPKE base mode under an outer ECDSA signature, a public
   commitment to each key, one HKDF without a salt for all uses, one invite secret for
   three, and no proof that a joiner holds its private keys. Each part is standard. The
   whole has an argument here and no proof.
6. **[The end](#the-end-of-a-thread)**, which is new. It rests on each client's clock and
   on the client keeping to it. Is it right that no reader can see it being broken?
7. **What is accepted rather than solved**: [no way to shut anyone out before the end
   once the owner is gone](#when-the-owner-is-gone), late removals, turns on the
   server's word, exact sizes, no forward secrecy, nothing post-quantum. Is it said
   strongly enough?
