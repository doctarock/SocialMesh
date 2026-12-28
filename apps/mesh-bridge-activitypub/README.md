# mesh-bridge

Copies communities from fediverse forums (PieFed, Lemmy and others that speak
ActivityPub) into SocialMesh, and carries replies back. The design is in
[docs/FEDIVERSE-BRIDGE.md](../../docs/FEDIVERSE-BRIDGE.md), the formats in
[SPEC.md §13](../../SPEC.md).

> **Tried with PieFed 1.9 and Lemmy 0.19.22 on a private test network, not yet
> with a real community.** Start with one that knows it's the first, without
> `--replies-out`.

## What you need

- A computer that's always on, with a domain name and a web server that does
  HTTPS (Caddy, nginx, …).
- Agreement from the moderators of each community you copy. Tell them:
  - posts and comments are copied as text and links, with the author's name and
    a link back; not votes, private messages, or posts marked sensitive;
  - edits and removals are passed on, but a phone that's offline keeps its copy
    until it hears, and that can't be guaranteed;
  - whether replies from SocialMesh will come back.

You're responsible for what your bridge sends out.

## Set up

```sh
cargo build --release -p mesh-bridge-activitypub     # target/release/mesh-bridge
export MESH_BRIDGE_HOME=/srv/mesh-bridge             # its own folder, never the one you post from
mesh-bridge init --domain bridge.example --operator "Kim, kim@bridge.example"
```

Point the web server at it. For Caddy, the whole configuration is:

```
bridge.example {
    reverse_proxy 127.0.0.1:8787
}
```

Then:

```sh
mesh-bridge follow '!water@piefed.example' --moderators-agreed --replies-out
mesh-bridge run
```

`mesh-bridge status` shows `accepted` once the community's server has answered.
From then on, new posts are copied. Older ones come in only when someone
comments on them. A Lemmy server that has never met your bridge takes about a
minute to start sending, and its community may stay `pending` until its next
post.

If the bridge says its request was refused, the other server probably couldn't
read `https://bridge.example/bridge`: check the web server and domain. It asks
again by itself.

The bridge is also a SocialMesh node (port 7842). To connect others to it, use
the ordinary client on its folder:

```sh
mesh --home /srv/mesh-bridge invite --addr bridge.example:7842
```

## Looking after it

| | |
|---|---|
| `mesh-bridge status` | communities, and people with accounts here |
| `mesh-bridge approve <ID>` | raise someone's limit from 5 to 20 posts a day |
| `mesh-bridge block <ID>` | carry nothing more of theirs |
| `mesh-bridge take-down <URL>` | ask for a post sent from here to be deleted |
| `mesh-bridge exclude <profile URL>` | someone asked not to be copied: remove their copies, make no more |
| `mesh-bridge reports` | reports other servers have sent |
| `mesh-bridge leave <community URL> --remove-copies` | stop copying, and take back the copies |

Limits: each community, 200 objects and 2 MiB a day in; everyone new to the
bridge together, 100 posts a day out.

The folder holds the keys of the bridge and of every account it makes. Those in
`bridge.db` aren't encrypted, even with a passphrase set. Keep it private, and
back it up: without it, the accounts can't be continued.
