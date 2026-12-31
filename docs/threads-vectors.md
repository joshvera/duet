# Shared thread test vectors

Part of the [shared thread format](threads-format.md), on a page of its own for its length.
Two tests read the values from this page.

## Test vectors

Made with a Python program that uses only its standard library and was first checked
against RFC 6979 A.2.5, RFC 5869 A.1, RFC 9180 A.5.1 and the XChaCha draft's A.3.1. Every
value was then recomputed with the OpenSSL 4.1 command line and was equal, and OpenSSL
opened the three HPKE wraps. The [crates](threads-format.md#crates) did the same for the
first draft. T1 ran them again on the bytes below, and [a
test](../crates/cli/tests/thread_vectors.rs) does.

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
- a signature cut short, `P` one over the cap, content with the hash of no body;
- `seen_seq` 0 after entry 1, a wrong `seen_log`, unknown type `0x02` after `closed`;
- a second `member_key`, a used key, a skipped or repeated member id;
- lists with a duplicate, out of order, too short or too long; a removal of id 0, of an
  id never given or already removed, of member 1, or one that leaves an invite open; a
  cancelled invite that has just joined;
- each owner-only type by another member, and a key change that missed a join.

And for **every way a body does not fit** (one bit changed, a byte too many or too few, a wrong
length, 39 bytes, over the cap of the envelope or of its type): the server refuses the entry,
and a client that is given it goes on without the body, with the same log hash as one that
got it whole.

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
- A `member_key` for this machine's own id with other keys stops its copy, and its own
  fingerprint never comes from the log.
- A refused `member_key` is sent again with the same bytes.
- Text written offline waits until the log is applied up to the `seq` of the connection.
- After a crash between the accepted `member_key` and the opened record, the joiner
  carries on without the link.
- A server gives receipts for entries that it does not show: the client seals nothing more. A
  server giving no receipts gets one batch. Retrying the same texts counts once.
  Even after eight refusals stop a source, the batch still counts against
  every source. Dropping one stopped entry frees only its own space.
  All retained seals are still recognized if they arrive later.
- **A server shows one member a history without a removal**, with a receipt for each entry and
  each entry in its place: that member goes on sealing, batch after batch, the removed one
  reads it, and nothing marks what the removed one writes. The log hash at the removal's
  `seq` differs from the owner's, and the owner's client prints both.
- Someone joins after a removal or a cancellation was queued: the next try removes them too,
  also after a restart, and the owner is told and can invite them again. Whoever was there
  before stays, however often it is tried, and a second guest who is late does not.
- **Each rule that [the model of joining and removal](threads-format.md#the-model-of-joining-and-removal)
  needs** has a test that fails without it, and recorded runs of real clients conform to that
  model, with a server that delays, refuses and forks. Where a client refuses an entry, the
  model refuses it too.
- An entry is refused, sealed again, logged and redacted. The refused one is then invalid, and
  so is each entry that followed it. If the refused one is logged instead, its text is there
  once, and what followed is sealed again after it.
- A producer is left only when the log shows an entry at its `n` that this machine did not
  seal. A removal that was given up is invalid once the next control entry is in the log.
- A body with one name twice in an object, at any depth and also when written with an escape,
  is unreadable.
- The owner's machine seals no body while a removal is pending, after it is refused, and
  after a restart in either state. If the refusal came from someone joining, the removal is
  sent again with them among the removed, without waiting for an answer.
- The same for a removal that only cancels an invite: it is sealed again after each refusal,
  after a restart, after another key change, and after someone used the invite. The hold
  ends when the invite and whoever used it are gone. Until then no `key_changed` is sealed,
  and no entry has a key for whoever used it, also if another join calls for a new key.
- With a link, its record and the ciphertext, a test opens what is written under the key in
  that record, also after the invite was made, and nothing that the owner's machine seals
  once the invite is cancelled.
