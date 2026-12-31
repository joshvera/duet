# Shared thread format

Status: draft, reviewed three times, [open points listed](#for-the-reviewer), implemented (T1).
Date: 2026-12-30. Version 1.

This fixes the bytes behind [shared threads](threads.md): what an entry is, what
is signed, hashed and encrypted, and how keys are made, shared and changed.
The [test vectors](threads-vectors.md) and the tests it needs have their own page.
It may still change until [a human cryptographer has reviewed it](#for-the-reviewer), which
has to happen before release. After that, any change means a new version.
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
  data that this format defines starts with one. Each label has one use, except `body`,
  `previous` and `invite-wrap`: each of these is in the `info` of the HKDF that derives a
  key, and also begins the associated data of what is sealed with that key. The two go
  into different functions, so neither can stand in for the other. HPKE uses the labels
  of RFC 9180 inside, and ours in its `info`.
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
- **People compare all 32 bytes of a log hash**, shown as 64 hex digits and never cut. A
  short one could be matched on purpose: a member who helps the server can sign as many
  entries as it takes.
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
- **A body in which any object has the same name twice is unreadable**, at every depth,
  names compared after their escapes are undone, and whether or not the reader knows the
  name. JSON parsers differ in which value they take, so two members could read two texts
  under one signature. This holds for every kind of body, for all of version 1.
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

1. `P` is at most 3,785, and exactly what a known type needs. The header and the
   signature are there in full.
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
    other known types it is.

**The body itself is not among them.** The log hash does not cover it, so if a bad one made
an entry invalid, two clients with the same log hash could disagree on whether the log is
valid, and one damaged body would stop everyone who fetches it. What follows the signature
**fits** if the length is that of the bytes after it, the envelope is at most 65,536 bytes,
and the body matches `body_hash` and has at least 40 bytes, and at most 1,064 for `created`
and `member_added`. [Below](#what-each-side-does-with-them) is what happens if it does not.

The signature is outside the log hash too, but it stays a rule: without it, nothing says who
wrote the entry. So a damaged signature does stop the clients that receive it.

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

**The server checks all of it before it stores anything**, and also refuses an entry whose
body does not fit, or that should have one and comes without. Its own limits, a thread
that has ended, and types it does not know are further reasons not to store an entry. They
never make a stored one invalid.

So with an honest server nothing can fail on a client. A client that sees an invalid
entry stops applying the log there, stops sending, keeps recording locally, and
tells its person that this server showed an invalid or a second history. It never
skips the entry and goes on, because every later right and key depends on it.

**A missing body is not an invalid entry, and one that does not fit is a missing one.**
A client drops it unread. The log goes on, and the body counts as "withheld by the server"
until a `redacted` entry for it arrives. A client may fetch it again.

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
3. **No content is sealed until the log is applied up to where the server says it is**: the
   `seq` it names on connecting, and every `seq` a receipt names, with that entry at that
   place. Otherwise text written offline goes out under a key that someone who was removed
   since still holds, or under the one in a used invite. The connection target
   belongs to that session. Receipts are shared across the replica's processes.
   An owner can queue a removal offline after a failed sync and sign it if
   no receipt is outstanding.
   **At most one batch of content is sealed beyond the machine's newest
   entry in the log**, 100 entries or 1 MiB across all sources. Each text
   counts once, even after repeated refusals or a stop under duty 8. Otherwise
   a server hiding a removal could collect another batch under the old key
   simply by refusing the first. One stopped batch can block every source.
   Each drop confirmed by a person frees the space charged to the discarded
   texts, allowing that much more to be sealed even under the same key.
   **These limits do not stop a server that shows this member a history of its own**, with the
   removal left out and every receipt kept. See [a hidden removal](#a-hidden-removal).
   Nor one that holds a removal back from everyone, the owner too: until it is in the
   owner's log, the others keep writing under the old key.
4. **Once the owner's machine has queued a removal, it seals no other body
   and selects no content for sending.** The same goes for a `key_changed`.
   Controls still go out. This holds even for a note already sealed and
   waiting for space. A batch already handed to a sender cannot be recalled.
   After the person confirms, the machine records the wish and the hold in
   one database transaction, whether or not the entry can
   be sealed yet. The removal is queued when that transaction commits.
   Until it is in the log, rule 8 allows only the old key, which the removed
   member holds. The hold ends when the log shows:
   - for a removal, everyone it removes and every invite it cancels as `removed`, by this
     entry or another. An open invite can hold a key that the hold is there to leave
     behind, and whoever used it meanwhile [is removed too](#removing-a-member);
   - for that and for a key change, also any later key as current;
   - in a closed thread, which takes no key change, only that everyone named is `removed`.

   **Until then the machine goes on trying, and does not only hold.** The entry is sent, and
   sealed again after each refusal, against the log as it is by then. That holds for a
   removal that only cancels invites as well: it is finished only when each invite **and
   whoever used it** is gone. Another key change does not end it.
   **A refusal never ends it.** Only the person can, by giving the removal up.
   **With the hold, the machine stores who was `keyed` when the removal was queued**, and
   which invites it cancels. A restart must not forget it.
5. New texts waiting under 3 or 4 stay on the machine unsealed, within the
   outbox's limits. Previously sealed texts can still wait here under 8.
6. Each machine writes control entries under a producer of their own. A
   refused control entry takes no place in a content producer's sequence.
   A hold under 4 still blocks content.
7. The clock is read before each entry is sealed and before each is sent. After
   [the end](#the-end-of-a-thread) neither happens.
8. **What is sealed after a refusal takes the refused entry's place**: the same producer and
   the same `n`. Retrying anything sealed after it also requires sealing again at
   the original `n`, since each names the entry before it in `prev`. **The producer
   changes only once the log shows another entry at that `n`** that this machine
   does not recognize. A local drop can leave such an entry in flight.
   If it takes the place of a stopped replacement, the competing seals and
   their followers are ruled out. Retry those texts under the new producer,
   retaining their batch charges until they are sealed again.
   For content refused as `Full`, retry the same bytes, including followers
   refused because the preceding entry did not fit. Count refused batches
   toward the three tries per connection. If the thread key changed, seal
   again under the current key, keeping the old hash.
   **Stop before a ninth possible seal of a waiting text.** Keep the hashes
   of all eight, even after a restart. Hold later texts from that source.
   When the log settles a place, a seal at the next place with a different
   `prev` can no longer be valid. Discard it and retry if there is room.
   Older copies can lack those headers, so an unknown predecessor still counts.
   Only a person may drop a stopped text. Discard its already sealed followers
   with it so none can be retried at a different place. Keep the local event
   numbers to recognize repeated input.

**A refusal proves nothing.** A dishonest server may have kept the signed entry, and it can
still appear in the log. Duty 8 makes sure that **only one of the two ever does**: rule 5
gives each `n` of a producer to one entry. Under a new producer both would be valid. The
server could then wait until the second was redacted, log the refused one, and so bring the
erased text back, on every machine and for good.

Either may still be the one that is logged. So the second one has [a key of its
own](#changing-the-key). Otherwise whoever sees the one would write under a key that the
other gave to someone else. A removal that is sealed again names at least every removed
member that the refused one named, and [whoever joined since](#removing-a-member). The
owner's machine can open either, since each key is wrapped for the owner too. If the
refused entry is the one that appears, what was sealed in its place is dead, and what
followed is sealed again after the one that is there. Giving a removal up drops every
control entry of this machine that is not in the log, also an invite or `closed`, since
each names the one before it. The person is told which before they agree. A removal that
was given up can take effect in the same way until this machine's next control entry is
in the log, and the person is told so.

**Entries sent again.** The same entry hash is answered with `duplicate` and changes
nothing. Above all, the body is not stored again if it was redacted. A different entry
hash for a known member, producer and `n` is refused. A replica restored from a backup
can run into that. The machine then syncs, finds the other entry there, and goes on under a
new producer. What still waited in that backup may have been logged since, and redacted
since. The machine cannot tell, and shares it again.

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

With an honest server, reading takes joining. The admission token alone never gives the key
or a body, so a stolen link cannot be used there without leaving a `member_key`. Whoever
also has the server's data [needs no join](#a-leaked-invite).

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
either, someone else used the invite: "already used, tell the owner". If the server
refuses the entry for another reason, such as a full thread, the joiner keeps it and its
keys and can send it again later.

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
So a machine shows its own from the keys on its disk, never from the log. **If the log has
a `member_key` with other keys for its own member id, it stops there** and tells its person
that someone else used the invite.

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

The new key's number is the header's `key` plus one. The key itself is random. **Every
`key_changed` and `member_removed` that is queued makes its own, and never takes one from an
earlier entry of either type, refused or only waiting.** The server can have given the
earlier one to someone whom this entry removes.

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
to key 1, checking each. One that cannot open its copy stops recording and says so. If a
previous key does not open or match, it is not used, and the person is told that earlier
entries stay unreadable. Recording goes on, since the current key is good.

The owner's machine changes the key at its next sync whenever a `member_key` is
newer than the last change. A join seen before sending `closed` displaces the
queued close so the key can change first. An already sent close can still reach
the log. After that, a `key_changed` can only be refused.
**While a removal or a cancelled invite is
[not finished](#writing-entries), it seals no `key_changed`**, whatever join calls for one:
that would give a key to whoever used the invite. The removal brings the new key.

### Removing a member

`member_removed` **carries the key change itself**. As two entries, a dishonest server
could deliver the removal and hold back the new key, or the other way round.

It has two lists: **cancelled invites** and **removed members**. The server refuses
everyone in either from then on, and deletes the records of the cancelled invites.

- Removing a member cancels every open invite too, since each could open the old key.
- An invite that is cancelled, or found expired and unused when the owner's machine
  syncs, goes in the first list. An expiry that only the server knows of does not
  bind a dishonest one. The key changes here too, for the same reason.
- **Whoever joins after the removal was queued is removed too.** They are `keyed` and no
  longer `invited`, so the entry is refused. The owner's machine syncs and sends the
  removal again at once, with a new key and with them in the second list. It can be the
  removed member, with a leaked link and new keys. The same goes for whoever uses an invite
  after its cancellation was queued, also if nobody else is being removed. That entry has a
  removed member, so it cancels the other open invites as well.
  Each invite can cause this only once, and [the hold](#writing-entries) lasts until the
  log shows them all out.
- **Whoever was there before is never removed for that.** What counts is who was `keyed` in
  the log of the owner's machine when the first removal was queued, member by member. A
  removal that was given up and is asked for again starts anew.
- **That can hit an honest person**, long after they joined if the owner's machine had not
  seen it. So it syncs before it asks its person to confirm, if it can reach the server. The
  person is told who else was dropped, and is offered a new invite for them. An id is never
  used again.
- **It does not help if the link was used before the removal was queued.** Such a guest
  counts as the invited person, gets every new key and reads on. The fingerprint is the only
  defence there. A dishonest server cannot make a late guest an early one, but it can make
  an early one late.

What this protects, and what it does not, is [below](#a-removed-member), and was checked
with [a model](#the-model-of-joining-and-removal).

### Leaving

**There is no entry for leaving.** `duet thread leave` only stops one machine from sharing and
fetching. The log does not show it, and to everyone else that member is still `keyed`: they
count toward the cap, every new key is wrapped for them, and their machine can come back.
Whoever holds that machine's keys can read on. That ends only when the owner removes them.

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
| Withhold the newest entries, from everyone or from some. A removal, key change or redaction is then late | Nothing inside the format. Even with repeated refusals the server gets at most one more batch unless a person drops stopped texts. Each confirmed drop allows that much more ([Writing](#writing-entries), 3). **The one-batch limit after removal assumes a single history and the removal already in the owner's log.** If the server withholds the removal even from the owner, the others keep writing under the old key. Only the owner's machine then says that it waits |
| Show members different histories, **each going on for as long as it likes** | The two can never be joined: an entry whose author had seen past the split fails rule 7 on the other side. But each is valid, with a receipt for every entry, and to a member it looks as if the others were silent. **Only comparing log hashes over another channel shows it**, so `duet thread status` prints the log hash, at any `seq` two people agree on. The worst case is [a hidden removal](#a-hidden-removal) |
| Choose the order of entries by different authors | Not before something the author had seen, and not within one producer |
| Say an entry was refused when it was not | One log can hold only the refused entry or its retry, [never both](#writing-entries). Each can be shown to a different side. That is two histories, as above |
| Drop or damage bodies | Shown as "withheld" |
| Damage a header or a signature | The client stops there, for good |
| Keep what it was told to delete | Nothing. Erasure relies on an honest server |
| **Move or end turns, mark entries `late`, and invent read positions** | Nothing. These are its word and are not signed. It can stop any agent's turn, as a teammate can |
| Keep a thread open after its end | Clients stop by their own clocks, and nothing new is sealed |
| Refuse service or lose the thread | Each replica has a full copy |

It cannot read a body, write or change an entry, add a member, use an entry in
another thread, or point a redaction elsewhere. The exceptions need
[a leaked invite](#a-leaked-invite) or a member who helps it.

After a server restore, clients that detect missing entries or a different history
stop and say so. They need a new thread. A client still on the restored prefix
can receive content again if the backup predates its redaction.

### A removed member

- **Alone**: keeps all it had, and gets nothing more from an honest server.
- **With the server's data**: also reads entries sealed under keys it had. That
  includes ones queued by machines that had not yet seen the removal, however late
  they arrive. Nothing sealed under a later key.
- **With a dishonest server**: can also have its own entries placed just before the
  removal, but only after the `seen_seq` that the removal names, and only for
  readers who have not applied the removal yet. **Those readers see no mark at first.**
  "Arrived while m3 was being removed" can be shown only once the removal itself is in
  their log, and by then an agent may have acted on the entry.
- **With a dishonest server that hides the removal**: goes on as a member, as below.
- **It reads nothing by someone who has seen the removal**, whatever the server does, from
  that person's next entry on. There is one exception: the removed member had also joined
  as the guest before it was queued. To everyone, that looks like the invited person
  joining, and only the fingerprint tells.
- **It reads nothing that the owner's machine seals once the removal is queued**, with the
  same exception, and only until the removal is given up. What was sealed before that, sent
  or not, is under the old key.
- **A cancelled link opens nothing that the owner's machine seals once the cancellation is
  queued**, also if someone uses it before that is in the log, unless it is given up.
- It cannot sign as anyone else. Knowing a thread key is never enough to write.

### A hidden removal

**A dishonest server can keep a removal from a teammate until the thread ends.** It splits
the log just before the `member_removed`. The owner gets the one side. The teammate gets the
other, which goes on with the teammate's own entries and those of the removed member. Every
entry in it is valid, every receipt holds, and every duty of the writer is kept. So:

- the removed member **reads everything that teammate writes** from then on, under the old
  key, and not just one batch of it;
- the teammate, and their agent, get what the removed member writes, as from a member and
  **without any mark**;
- the owner and whoever is on their side get none of it, and see that teammate as silent.

It lasts until [the thread ends](#the-end-of-a-thread), or until two people on different
sides compare log hashes. The same goes for a hidden `key_changed` after a leaked invite,
and for a hidden `redacted`, which leaves the text with whoever is on the other side.

- **After a removal the owner's client prints its `seq` and log hash**, once, and each
  teammate compares them with `duet thread status THREAD --at SEQ`, over a channel that is
  not the thread. Another hash, or no such entry on a machine that is connected, means that
  this teammate may still be sharing with whoever was removed.
- **Compare at that `seq` or a later one.** At an earlier one the hashes are the same on both
  sides, and prove nothing. If they are the same at the removal, that teammate has it, and
  what they write from then on is safe as above. What they wrote before may not be.
- `duet thread status` says how old the owner's newest entry is, since the other side can
  show nothing newer of the owner's. It is a hint and no more: an owner may have had
  nothing to say. A client counts no entry as newer than the moment it fetched it.
  Version 1 has no regular check-in by the owner. It is
  [planned for v2](threads.md#milestones).
- **Removing whoever runs the server protects very little.** They can do all of this alone,
  and keep every ciphertext. Start a new thread on another server instead.

### The model of joining and removal

[thread_members.spock](specs/thread_members.spock) has the owner, two others and Mallory, who
is removed. The server is Mallory's. It keeps everything that anyone signed, and shows each
person any of it that passes the rules on their side, in any order, or never. With
[spock](https://github.com/leostera/spock) 0.21.0:

```bash
spock check --max-memory 16G docs/specs/thread_members.spock
```

- What must hold is what is said above of whoever has seen the removal, of the owner, of
  one batch, and of comparing. The model does not cover a person's
  decision to drop stopped texts and free batch space.
- Each `bug_` model leaves out one rule, and then something of that breaks: the key change
  inside the removal, a new key each time, cancelling the invites, the hold after a removal
  and after a cancellation, what ends it, the limit of one batch, the key of the log as
  seen, rules 4 and 7, the two lists, comparing at the removal and not before it, removing
  whoever joins after a removal or a cancellation was queued, and keeping whoever was there.
- The `gap_` models are what stays open: a hidden removal, one that is held back from
  everyone, a link that was used before the removal was queued, [a stolen
  link](#a-leaked-invite), and an honest person who is removed for joining late.
- **It does not show** that anything ever finishes, or that a key change without a removal
  needs its hold or the check of its key number. It has one removed member and one invite.
  Redaction, receipts, a removal that is given up, a machine that forgets, the end and the
  cryptography are not in it.

### A leaked invite

| | Honest server | Dishonest server, or its data was copied in time |
|---|---|---|
| Not used yet | Whoever comes first joins as that member, and reads everything until removed. The owner is shown the join, and the real person is told "already used". Without joining, only headers can be read | The same. And without joining, which nobody can see, the link opens all that is written under the key in its record or an earlier one, **also after the invite was made**, until the next key change |
| Used | Nothing. The record goes only to the member who joined, and is then deleted | Opens everything up to that key change, and what is written by anyone from whom [the key change is hidden](#a-hidden-removal) |
| Expired or cancelled | Nothing | As if used, up to the key change that the removal brings |

**The record has the key that was current when the invite was made**, and everyone goes on
writing under that key. So as long as an invite is open, what anyone writes can be read
through the link, given the record and the ciphertext. Cancelling it changes the key, which
protects what is written from then on and nothing from before.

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

The format's caps are part of version 1 and [its rules](#rules-for-every-entry), and no
reader lets more pass: a public part over its cap makes the entry invalid, and a body over
its own counts as missing. The server's are the starting values of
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

All are added. Features were read in the published sources, whose checksums match
`Cargo.lock` or the crates.io index, and the set below was built together once, for the
first draft of the [test vectors](threads-vectors.md).

| Crate | For | State |
|---|---|---|
| `p256` 0.14.0, `ecdsa` | Signatures | In the workspace with that feature. `Signer` uses RFC 6979. No independent audit, by its README |
| `ecdsa` 0.17.1 or later | Behind `p256` | In `Cargo.lock` since T1. 0.17.0 is withdrawn |
| `sha2` 0.11.3 or later, `getrandom` 0.4, `secrecy` 0.10 | Hashes, randomness, secrets in memory | In the workspace. `sha2` 0.11.2 is withdrawn, and `Cargo.lock` has had 0.11.3 since T1 |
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

## For the reviewer

Two independent reviews shaped this text. The second found no new attack on the format and
asked for corrections to the redaction rule, the hold after a refused removal and T1's
tests. The review of T1's code changed duties 3 and 4 and added the check of one's own keys in
the log. A third review, of the design, then asked for duty 8, for a body that does not fit
to count as missing, and for the plain account of [a hidden removal](#a-hidden-removal).
All of these are in. A second review of T1 checked what the third one asked for again, in
the text and in the code, and found it done.

**A human cryptographer must review the format and its implementation before version 1 is
released or used for any real thread.** T1 can be merged without that. **Until then the
format may still change, and threads made earlier may stop working.** What to look at,
hardest first:

1. **[Joining](#joining)**, as rewritten: the admission token gives headers,
   `member_key` is sent before the thread key is seen, and the record goes to the new
   signing key only.
2. **[The rules](#state-and-checks).** Are they complete, and can two readers with one log
   hash still disagree, now that only the signature is judged and not covered by it? Are
   they enough when the server is dishonest and helped by a removed member or a leaked
   invite?
3. **[The duties when writing](#writing-entries).** They cannot be checked from the log.
   Duties 3 and 4 limit what is sealed under an old key when a server stalls, and **do
   nothing against [one that forks the log](#a-hidden-removal)**. Is the attacker of
   [the model](#the-model-of-joining-and-removal) strong enough? Does duty 8 leave any way
   for a refused entry to come back beside its retry?
4. **Redaction.** Does a kept header with `body_hash` hide the erased text from someone who
   has the thread key, with ChaCha20 and SHA-256 taken together?
5. **The combination**: HPKE base mode under an outer ECDSA signature, a public
   commitment to each key, one HKDF without a salt for all uses, one invite secret for
   three, and no proof that a joiner holds its private keys. Each part is standard. The
   whole has an argument here and no proof.
6. **[The end](#the-end-of-a-thread)**, which is new. It rests on each client's clock and
   on the client keeping to it. Is it right that no reader can see it being broken?
7. **What is accepted rather than solved**: [no way to shut anyone out before the end
   once the owner is gone](#when-the-owner-is-gone), [removals that a server can hide until
   the end](#a-hidden-removal), turns on the
   server's word, exact sizes, no forward secrecy, nothing post-quantum. Is it said
   strongly enough?
