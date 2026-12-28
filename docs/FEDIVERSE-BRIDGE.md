# Communities and a fediverse bridge: design

Status: **built, and tried against PieFed and Lemmy on a private test network;
not yet with a real community.** Communities, copies, the bridge, replies out
and threads out are written (milestones 1–5). The exact formats are in SPEC.md
§13, and how to run a bridge is in
[its README](../apps/mesh-bridge-activitypub/README.md).

[PieFed](https://join.piefed.social) is a forum whose servers exchange posts
over ActivityPub, the protocol of the "fediverse" (Lemmy, Mbin, Mastodon).
Its servers need the Internet, domain names and administrators; SocialMesh
needs none of them. This proposes:

- **communities and titled threads** in SocialMesh itself, useful with or
  without a bridge;
- **a bridge**: an optional program, run by anyone with a server, that copies
  chosen fediverse communities into the mesh and, later, carries replies
  and posts back out.

## Decisions

1. **The bridge is a separate program.** No node needs one, and nothing in the
   core protocol depends on the Internet, DNS or ActivityPub.
2. **Reading comes first.** Fediverse to mesh is built and tried before
   anything goes the other way.
3. **A copy says it's a copy.** The bridge signs what it copied and where
   from. It never makes it look as if the original author signed it.
4. **Replies to a copy go back out by default**, if its bridge sends replies.
   The reply screen says so and has a switch to keep the reply on the mesh.
   New threads go out only if their author asks. Anonymous posts never leave.
5. **Only communities that agreed are copied.** Text and links only at first.
6. **ActivityPub, not PieFed's own API**, so the same bridge should also work
   with Lemmy and Mbin.

## 1. Communities and threads

Posts today have a body and an optional parent: no title and no community.
Two new object kinds add them, with no change to the object encoding
(SPEC.md §3).

**A community** is a keyed object, updated the way a site is (SPEC.md §10.1,
§10.3): `kind` = `community`, signed by a key made for it, whose identity ID
is its address. Its body:

```
socialmesh-community 1
version <u64>
name <text>
[bridge <identity ID>]  (copied communities: the bridge allowed to put copies here)
[origin <URL>]
[replies out]           (its bridge sends replies)

<description and rules, markdown>
```

**A thread** has `kind` = `thread`, no parent, and may be signed or not, like
any post. Its body:

```
socialmesh-thread 1
community <address>
title <text>

<text, markdown>
```

Replies stay ordinary `post` objects whose parent is the thread or another
reply, so replying needs nothing new.

Anyone can post to a community; holding its key gives no power to stop them.
The key holder can publish signed lists of threads to hide, and each reader's
client decides whether to apply them (README §16).

## 2. Copying in

```
PieFed / Lemmy server  --ActivityPub-->  bridge  --mesh links-->  phones
                                                                  (and on, offline)
```

The bridge has an ActivityPub actor. It follows a community, whose server then
sends it new activity, wrapped in `Announce`.

| Fediverse | Mesh |
|---|---|
| Community (`Group`) | a `community` object, key held by the bridge |
| Post (`Page`) | a `mirror` object, no parent |
| Comment (`Note`) | a `mirror` object, parent = the copy it replies to |
| Edit (`Update`) | a new `mirror` with the same `source` |
| Author deletes, moderator removes | a `mirror.removed` notice |
| Votes, private messages | not copied |

A `mirror` is signed by the bridge's own key, never its operator's posting
identity:

```
socialmesh-mirror 1
source <original post's URL>
author <original author's URL>
published <u64, ms>
updated <u64, ms>
community <address>
title <text>            (posts only)

<text, markdown>
```

- The text is the author's markdown source where the server sends it,
  otherwise the HTML reduced to plain text. Anything over the body limit
  (64 KiB) is cut, and says so.
- Posts marked sensitive aren't copied.
- Images and link previews aren't copied; their links are kept. Clients
  MUST NOT load a link by themselves, only when the person opens it: an
  automatic load would show the site who is reading.
- A comment whose parent the bridge doesn't have waits while the bridge
  fetches the parent, and is dropped if it can't.

**What a reader sees:** "@sam@piefed.social, copied by *Riverside bridge*", with
the link. ActivityPub servers vouch for a post to the server they send it to,
and that proof can't be passed on, so a reader trusts the bridge to have copied
faithfully. A copied community
names its one bridge, so nobody else can put copies in it: following the
community means trusting that bridge.

**Two bridges, one post** gives two objects. Each shows
only in its own bridge's community; replies written on the mesh show under both.

**Edits and removals.** From one bridge, the copy with the highest `updated`
is shown, and replies to any version gather under it. On a `mirror.removed`
notice signed by the same bridge key, clients hide the copies and nodes drop
them and stop offering them. This is a request, not a guarantee: a phone that's
offline keeps its copy until the notice reaches it, and a modified client can
ignore it. Communities must be told so before they agree (§4).

**Volume.** A busy community could crowd local posts out of small phones and
slow links:

- the bridge caps each community (proposed: 200 objects and 2 MiB a day);
- nodes give mirrors their own share of storage (proposed: 25%) and send them
  after everything written on the mesh;
- mirrors retire when peers stop pulling them (as in the private messages proposal).

## 3. Sending out

Built only once §2 has proved itself. Every post that goes out has a **permit**:
a small signed object, `kind` = `bridge.permit`, whose parent is the post and
whose body names one bridge and the destination community.

**Replies: on by default.** When someone signs a reply in a copied thread, and
the community says `replies out`, the client publishes a permit with it,
naming the bridge that made the copy. Before posting, the reply screen says
"Also goes to piefed.social, under your name", with a switch to turn that off
for this reply or for good. With no Internet, reply and permit travel the mesh
together until they reach the bridge. If the bridge is gone or refuses, the
reply is still on the mesh.

A reply can only go out if what it answers is on the fediverse too. If its
parent stayed on the mesh, so does the reply, and the client says so.

**New threads: only when asked.** The author picks the bridge and community,
and the client makes the permit.

**Accounts.** The bridge gives each person a fediverse account, such as
`@sam@bridge.example`, marked as bridged and showing their mesh identity. Their
first permit asks for one, so there's no separate sign-up. The account's key is
on the bridge, so **the bridge could post in their name there**. It can't do so
on the mesh. The client explains this once, before the first reply goes out,
and sends nothing out until the person has agreed.

The bridge sends a post only if:

- the same identity signed the post and the permit;
- the permit names this bridge;
- the operator hasn't blocked that identity;
- the person is within their limit (proposed: 5 posts a day for a new identity,
  20 once the operator approves it), and the bridge within its limit for all
  new identities together (100 a day), since anyone can make many keys.

**Anonymous posts never cross.** Ownerless posts can't have a permit. A
thread-anonymous key looks like any other key on the wire, so two checks enforce
it: clients MUST NOT make a permit with one, and nodes refuse to publish one. A
bridge can't make this check itself. An anonymous reply to a copy is allowed
and stays on the mesh; the reply screen says so.

**Replies come back** as mirrors whose parent is the original mesh post, so
people with no Internet connection can follow the conversation. Answers to
those go out by default too, like any reply to a copy.

**Taking it back.** A later permit marked `withdraw` makes the bridge send
`Delete`. Other servers are asked to delete; they may not.

**No loops.** Bridges never send out `mirror` objects, and never copy in posts
by their own accounts or by accounts marked as bridged. Each permit names one
bridge, so two bridges can't both send a post.

## 4. Being a good neighbour

People posting on PieFed didn't sign up for copies on strangers' phones, and
other servers will block a bridge that behaves badly.

- **Communities opt in.** The operator asks the moderators, saying what's
  copied, that removal can't be guaranteed, and whether replies will come back.
  Only public communities.
- **People opt out.** Authors with `#nobridge` or `#nobot` in their profile are
  never copied. Anyone can ask the operator to exclude them, which also
  removes existing copies.
- **It's plain what it is.** The bridge's actor is marked as automated, with
  a page naming its operator, what it copies, and how to reach them.
- **Moderation passes through.** Removals there become notices here. A person
  banned from a community there can no longer send to it.
- **The operator is responsible** for what their bridge sends out, and can
  refuse anyone. Being refused by a bridge changes nothing on the mesh.

## What others can see

| Observer | Sees |
|---|---|
| Fediverse servers | the bridge, which communities it follows, posts sent out |
| Fediverse servers | not who on the mesh reads the copies |
| The bridge | everything it copies; who has an account, and which posts they permit |
| Everyone on the mesh | mirrors, permits and notices: all are public objects |
| Someone holding a phone | the copies on it, like any cached post |

What this does **not** protect:

- **A bridge can lie:** invent, alter or leave out copies. Comparing two
  bridges, or opening the source, shows it.
- **A bridge can be shut down**, since it has a domain, a server and an
  operator. Copies already on the mesh keep moving.
- **Sending out ties identities together.** Sent posts are public, searchable
  and linked to that mesh identity for good. Because replies go out by default,
  the reply screen has to make that plain every time.

## Alternatives considered

- **Making SocialMesh speak ActivityPub.** Every participant would need a
  reachable server, which rules out phones with no Internet.
- **Polling a server's API instead of following.** Needs no domain, so any home
  relay could do it. But it can miss edits and removals, and communities can't
  see or block it. Not proposed.
- **Changing PieFed to speak SocialMesh.** Possible later, by its developers'
  choice. Nothing here needs it.

## Milestones

1. **Communities and threads** (§1) in the protocol, CLI and Android. Useful
   alone.
2. **Showing mirrors:** the `mirror` and `mirror.removed` kinds, grouping,
   trusted bridges and storage share, tested with made-up data.
3. **Read-only bridge** (`mesh-bridge-activitypub`): tested against our own
   PieFed and Lemmy servers, then with one community that has agreed.
4. **Replies out** (§3): permits, accounts, withdrawing, answers back.
5. **New threads out** (§3).
6. **Images**, if communities want them: stripped of metadata and sent as
   attachments.

Milestone 1 is worth doing whatever happens to the rest. Sending out is built
too, but a bridge should run read-only (without `--replies-out`) with a real
community first.

## Open questions

- Should copied communities be separate from mesh ones, or can a mesh community
  adopt a fediverse one, so that both sets of threads show together?
- How does the author learn that a reply arrived? The bridge could publish a
  signed notice with its fediverse link; until then the client would show
  "waiting for the bridge".
- Should a bridge refuse replies that took too long to reach it, and after how
  long?
- Are the limits right (200 objects and 2 MiB a day, 25% of storage)? To be
  tuned with real phones; the sound modem should probably skip mirrors.
- Licences: SocialMesh is MIT and PieFed is AGPL. Exchanging messages with it
  is fine; copying its code in is not. Any ActivityPub library needs its
  licence checked before use.

## Checked with real servers

On 27 December 2026, with PieFed 1.9 and Lemmy 0.19.22 running unmodified on a
private network with no Internet. On both: following, posts, comments, edits
(titles too), deletions, moderator removals and restores, community bans, links,
posts marked adult (not copied), replies and threads out, answers back, authors
notified, withdrawing. Leaving was tried on PieFed only. Deleted accounts and server-wide bans that
remove posts take the copies with them. Reports from PieFed arrive; one made on
Lemmy didn't.

What they do that isn't obvious:

- **Lemmy starts sending to a new server up to a minute after first contact, and
  skips anything before that**, including its acceptance of our follow. So a
  post from a community we asked to follow counts as acceptance. Posts made
  in that first minute are missed.
- **Lemmy sends account deletions and server-wide bans only to servers that
  describe themselves at `https://<domain>/`** as an `Application`.
- **A deleted account's key goes with it.** If its own server says it's gone,
  that stands in for the signature on its `Delete`.
- PieFed sends server-wide bans only to server software it knows, so not to a
  bridge. When a ban removes posts, their removals do arrive.
- Plain-text replies display correctly on both, but an app that shows a
  comment's source may show Markdown escapes (Lemmy) or literal tags (PieFed).

Not checked: Mbin, NodeBB and others; servers that require signed fetches; how
it holds up in a busy community.
