# Matrix

The reference for the Matrix homeserver code in this repository. Later Matrix
work cites it for layout and conventions. Read `docs/ARCHITECTURE.md`
decision 18 and `docs/ADDING_A_PROTOCOL.md` first: Matrix is a protocol
adapter, and this file says what is specific to it.

## 1. What it is

A Matrix homeserver core that plugs into WiredBE as a second protocol beside
ActivityPub. It is compiled only with the `matrix` cargo feature, which is not
in `default`, and enabled at runtime with `PROTOCOLS=...,matrix`. A build
without the feature contains no Matrix code; an instance without `matrix` in
`PROTOCOLS` serves no Matrix route.

A Matrix web client (WiredFE) and Element both talk to it. Nothing is bridged
between ActivityPub and Matrix: a Matrix room is not a Mastodon timeline, and
an ActivityPub status never becomes a Matrix event or the reverse.

## 2. Behaviour

### Client API

Clients use the spec client-server API under `/_matrix/client`. Every
endpoint follows the spec's request and response shapes, status codes and
error codes. Federation is the spec server-server API under
`/_matrix/federation`, key queries are under `/_matrix/key`, and media is
under `/_matrix/media` and `/_matrix/client/v1/media`.

### Login

Login is the Matrix 1.15 OAuth 2.0 API, served by the existing `/oauth`
endpoints. The Matrix scopes are:

- `urn:matrix:client:api:*` and `urn:matrix:client:device:<id>`;
- the older `urn:matrix:org.matrix.msc2967.client:api:*` and
  `urn:matrix:org.matrix.msc2967.client:device:<id>` spellings, which Element
  still sends.

Both spellings are accepted and mean the same. The device id in a
`device:<id>` scope names the Matrix device the access token belongs to.
Password `POST /_matrix/client/v3/login` and `POST /_matrix/client/v3/register`
also exist.

The frontend's consent approval (`POST /oauth/authorize` with a bearer token)
may grant the Matrix scopes. Its session token is a trusted app's token with
`read write follow push`, which never holds `urn:matrix:client:api:*` and can
never hold the freshly generated `device:<id>` scope, so the Matrix scopes
(`urn:matrix:` prefix, both spellings) are checked apart from the rest: they
are approvable when the approving token holds both `read` and `write`, or
already holds the Matrix API scope. The device scope never needs to be held.
Every other requested scope must still be covered by the token, and the
approving token's app must still be trusted.

Password login issues an ordinary OAuth token pair to the internal application
"Matrix password login", with the Matrix API scope and the scope of one device
(a given `device_id` is reused and its old token revoked; otherwise a new one is
generated). It uses the OAuth password grant's account checks, refuses accounts
with two-factor authentication, and counts in the `authentication` rate-limit
bucket. `POST /v3/logout` revokes the token and deletes its device,
`POST /v3/logout/all` does so for every Matrix token and device of the user, and
`POST /v3/refresh` redeems the refresh token of a password login through the
OAuth refresh code.

### Registration and user-interactive auth

`POST /_matrix/client/v3/register` creates a full `WiredBE` account through
`create_local_user_without_email`, the path `POST /api/v1/accounts` takes: the
account keeps exactly the requested localpart as its Matrix identity (any
localpart the Matrix rules allow: `a-z 0-9 . _ = - / +`), every enabled
protocol claims an identity, and no email is needed. The nickname is the
localpart when that is a valid free nickname; otherwise it is derived from it
(every character outside `[a-zA-Z0-9_-]` becomes `_`, cut to the nickname
length, with `_2`, `_3`, … appended while the nickname is taken or reserved),
and the Matrix identity is requested explicitly so it stays the localpart. `MATRIX_REGISTRATION` decides the flow: `open` offers
`[m.login.dummy]`, `token` offers `[m.login.registration_token]` (a `WiredBE`
invite token, spent with the account and skipping moderator approval), and
`closed` answers 403 `M_FORBIDDEN`. `kind=guest` is 403
`M_GUEST_ACCESS_FORBIDDEN`. The username is checked before the
authentication: the adapter's `validate_identifier` alone judges it
(`M_INVALID_USERNAME`), then it must be free in `matrix_accounts`
(`M_USER_IN_USE`). The answer's `user_id` is the requested localpart, and the
shared-secret `/_synapse/admin/v1/register` follows the same rule. An account that
still awaits a moderator is created and the answer is 403 `M_FORBIDDEN`.
`inhibit_login` answers `user_id` alone; otherwise the answer is a login's.
`GET /v3/register/available` and
`GET /v1/register/m.login.registration_token/validity` answer the checks, and
all three routes count in the `matrix_registration` rate-limit bucket.

`src/matrix/uia.rs` is the reusable user-interactive auth. `require_uia`
takes the flows an endpoint accepts and its body and returns the `Completed`
session, or the 401 `MatrixError` with `flows`, `params`, `session` and
`completed` (plus `errcode` and `error` when a stage failed). Sessions live in
`matrix_uia_sessions` for 30 minutes and survive a completed flow, so a
client may retry after an error; the endpoint deletes the session once it has
done its work, and creating a session sweeps the expired ones. The stages are
`m.login.dummy`, `m.login.password` (the signed-in user's password, for later
endpoints) and `m.login.registration_token`. The clock is the context's `now`.

### Account endpoints

`src/matrix/client/account.rs` serves `GET /v3/account/whoami`,
`GET /v3/capabilities` and `GET /v3/account/3pid` (always `[]`; every write to
3pids is 403 `M_FORBIDDEN`). `m.change_password` is off for an account with no
password. `m.preview_url` follows `MATRIX_URL_PREVIEWS`. `POST /v3/account/password` and `POST /v3/account/deactivate` ask for
`m.login.password` and are refused (403) for an account with no password. A
password change stores the hash and hands the plaintext to every protocol in one
transaction, then fires `PasswordChanged`; `logout_devices` (default true)
deletes every other Matrix token and device in that transaction. Deactivation
is `WiredBE`'s own account deletion (`start_deletion`), refused while
`ALLOW_ACCOUNT_DELETION` is off; it also stamps
`matrix_accounts.deactivated_at`, sets `erased` when asked, deletes the
devices and answers `id_server_unbind_result: "no-support"`.

### Shared-secret registration

When `MATRIX_REGISTRATION_SHARED_SECRET` is set, Synapse's
`/_synapse/admin/v1/register` exists for test harnesses and operator scripts;
without the secret the path is a 404 `M_UNRECOGNIZED`. `GET` returns a
`nonce`, kept in the UNLOGGED `matrix_register_nonces` table for 60 seconds and
spent by the first `POST` that names it, whatever that `POST` answers. `POST`
takes `nonce`, `username`, `password`, `admin`, optional `displayname` and
`mac`, the hex HMAC-SHA1 of `nonce \0 username \0 password \0 ("admin" |
"notadmin")` keyed with the secret and compared in constant time. A bad `mac`
or an unknown, expired or spent nonce is 403 `M_FORBIDDEN`; a taken name is
400 `M_USER_IN_USE`. The account is made like a `/v3/register` one (no UIA, no
policy check; a moderator-approval wait is cleared), `admin: true` sets the
`WiredBE` admin flag, and the answer is `access_token`, `user_id`,
`home_server` and `device_id` of a new device, signed in like a password login.

### Server notices

Setting `MATRIX_SERVER_NOTICES_LOCALPART` turns on server notices (Synapse's
`server_notices` block); unset, they are off. A WiredBE admin sends one with
Synapse's `POST /_synapse/admin/v1/send_server_notice` or
`PUT /_synapse/admin/v1/send_server_notice/{txnId}`, authenticated by the
admin's Matrix access token; the body is `user_id`, `content` and optionally
`type` (default `m.room.message`) and `state_key`, and the answer is
`{"event_id": ...}`. A caller who is not an admin is 403 `M_FORBIDDEN`; with
notices off the answer is 400 `M_UNKNOWN` "Server notices are not enabled"; a
`user_id` on another server is 400 `M_UNKNOWN`, one this server does not know
is 404 `M_NOT_FOUND`, and a body without `user_id` or `content` is 400
`M_MISSING_PARAM`. The `PUT` form is idempotent per admin and transaction ID;
the transaction is kept in `matrix_event_txns` under the system user.

The notices come from an internal `Application` account whose nickname,
`internal.notices`, can never be registered (`src/matrix/server_notices/account.rs`,
modelled on the instance actor). It has no password and no `ActivityPub`
identity row, is created on the first notice, and is hidden from searches,
listings and counts by the `NOT_INSTANCE_ACTOR` SQL fragments and from the
Matrix user directory. Its Matrix localpart is the configured one and its
display name is `MATRIX_SERVER_NOTICES_DISPLAY_NAME` (default "Server
Notices"); an existing account keeps its localpart and follows the display name.

Each user has one private notices room (`matrix_server_notice_rooms`), named
`MATRIX_SERVER_NOTICES_ROOM_NAME` and made on the first notice. The system user
creates it, the user is invited, and the room is tagged `m.server_notice` in
the user's room account data. The user's default power level there is -10, so
only the server writes. Later notices reuse the room: a user who left is
invited again, one who is joined or still invited just gets the event.
`POST /rooms/{roomId}/leave` while invited to a notices room is 403
`M_CANNOT_LEAVE_SERVER_NOTICE_ROOM`; after joining, leaving is allowed.

### Application services

`WiredBE` loads the registration files named by
`MATRIX_APP_SERVICE_CONFIG_FILES` (bridges and bots), which may then use the
client API, own their namespaces and are pushed what they follow.
Registration, authentication, accounts, namespaces, what is pushed, user and
alias queries, ping, `?ts=`, the rate-limit exemption and the per-network room
directory are in [`MATRIX_APPSERVICES.md`](MATRIX_APPSERVICES.md).

**Unstable flags.** Registration keys bridges set, all `false` by default;
details under "Encryption for bridges" there.

| Flag | What it does |
|---|---|
| `de.sorunome.msc2409.push_ephemeral` | typing, receipts and presence under `de.sorunome.msc2409.ephemeral`, and to-device messages under `de.sorunome.msc2409.to_device` (MSC4203; the stable `receive_ephemeral` sends these too) |
| `org.matrix.msc3202` | one-time key counts, unused fallback key types and device-list changes in transactions |
| `io.element.msc4190` | the service creates and deletes its users' devices without UIA; appservice login is refused and `/register` needs `inhibit_login: true` |

**Delivery, retries, queue.** Events (and, when a registration asks,
ephemeral data, to-device messages and device-list changes) for a service with
a `url` wait in `matrix_appservice_outbox`.
One `matrix.appservice_send` job per service, on `matrix_federation_out` (so it
must be in `JOB_QUEUES`), sends them in order as
`PUT {url}/_matrix/app/v1/transactions/{txnId}`, at most 100 events, 100
ephemeral items, 100 to-device messages and 500 device-list changes per
transaction and one transaction at a time. Transaction IDs
increase per service (`matrix_appservice_streams`). A 2xx answer deletes the
rows; otherwise the same rows are sent under the same ID after 2^n seconds
(n up to 9), without limit: nothing is dropped. Startup and the minutely
`matrix.appservice_sweep` schedule any queue without a job. Rows of a service
that is no longer registered stay in the table.

### Libraries and room versions

`ruma` supplies IDs, event types, canonical JSON, signatures and state
resolution (`ruma::state_res`). The server does not reimplement them.

Room versions 3 to 12 are supported (all `stable` in `/capabilities`). Version
11 is the default for a new room. Any other version (1 and 2 included: their
`$id:server` event IDs and state resolution v1 are not implemented), on
create, upgrade or federated join, gives `M_UNSUPPORTED_ROOM_VERSION`.

Versions 3 to 9 share the event structure of version 10. What differs:

- Event IDs: version 3 uses standard unpadded base64 (`+` and `/` may occur),
  version 4 on URL-safe base64. Ruma's reference hash picks the alphabet from
  the version's rules. Every outbound federation path segment goes through
  `federation::fetch::encode`, so `/` becomes `%2F` and `+` `%2B`; inbound
  routes get the decoded segment.
- Versions 3 to 10 carry `creator` in the create content (`creators()` reads
  it, falling back to the sender) and a top-level `redacts`.
- Versions 3 to 9 may hold power levels written as strings (`"50"`). The
  server's own readers (`push/evaluate/power.rs::level_of`, upgrade plans,
  restricted joins, redaction checks) accept them; an upgrade into version 10
  or later rewrites them as integers.
- Knocking is version 7+, restricted joins 8+, `knock_restricted` 10+, key
  validity checks 5+, strict canonical JSON 6+; ruma's rules enforce these.
  Out-of-range integers in version 3 to 5 events are still refused when the
  event is parsed.

A room upgrade (`POST /rooms/{roomId}/upgrade`) moves every local alias of the
old room to the new one (`matrix_room_aliases.room_id`), after the new room
exists and before the tombstone. The old room then gets an
`m.room.canonical_alias` without the moved aliases (empty content when none
remain) if the upgrading user may send it, and is skipped silently otherwise.
The new room keeps the copied canonical alias, which is now valid. A room that
was in the directory is published under its new ID and unpublished under the
old one.

A user's per-room settings follow them into the replacement room, as in
Synapse (`copy_user_state_on_room_upgrade`): their `room` push rule whose ID is
the old room, their `override` and `underride` rules with a `room_id` condition
on the old room (copied with the new room in the condition), and their `m.tag`
tags. It runs for the upgrading user when `/upgrade` ends, and for a local user
who joins a room whose `m.room.create` has a `predecessor` they were joined to:
by a local or remote join, and for the creator of a room made with
`creation_content.predecessor` (a manual upgrade). Disabled rules are not
copied, and nothing the user already has for the new room is overwritten. A
failure to copy is logged and never fails the join or the upgrade.

### Server name

`MATRIX_SERVER_NAME` is the domain in every local user ID, room alias and
event ID origin. It must never change once the server has federated: other
servers hold signed events that name it. Delegation (serving Matrix on a host
or port other than the server name) is through `/.well-known/matrix/server`.
`/.well-known/matrix/client` is served as well, and `/.well-known/matrix/support`
when the instance has an admin contact (otherwise 404). The version endpoints
are `GET /_matrix/client/versions` and `GET /_matrix/federation/v1/version`.
An account with a Matrix identity lists its `matrix:u/...` URI in its WebFinger
`aliases`, and `NodeInfo` adds `matrix` to `metadata.features`.

### Sync

Sync is the spec `GET /_matrix/client/v3/sync`: `since` tokens, filters, long
polling with `timeout`, `full_state`, `set_presence`, and the room, account
data, to-device, device-list and one-time-key sections.

The route is `client/sync.rs`; the logic is in `sync/`, one `build_*` function
per response section, each in its own file and each reading the same
`SyncContext` (`response.rs` calls them). `rooms.join` (`joined_rooms.rs`) is
built: an initial sync, a room joined since `since` and `full_state=true` send
a room whole (the newest `limit` visible events, `limited`, a `prev_batch`,
and the state at the start of the timeline less the timeline's events); an
incremental sync sends the rooms with events in `(since.rooms, now.rooms]`,
with the state delta between `since` and the timeline's start. As Synapse's
`_load_filtered_recents`, a room seen afresh (initial sync, newly joined, sent
anew) takes its timeline in topological order, `(topological_ordering,
stream_ordering)` among the events persisted up to `now.rooms`, with a
topological `prev_batch` just before its first event; every other timeline is
in stream order with a stream-token `prev_batch`. A room joined since `since` is also `limited` when the user
may see an earlier event the timeline left out, including one the timeline
filter dropped (`timeline.rs::left_out`). The `presence` section of an
incremental sync also carries, once, the current presence of every user who
began to share a joined room with the user in `(since.rooms, now.rooms]`, in
both directions (`Presence::newly_shared_since`), unless presence is off.
The other sections are empty until they are built. A request
with a `since` and a `timeout` that finds nothing new subscribes to the
notifier first, computes, and parks; when woken (or at the timeout, at most
30 s) it computes once more. `unsigned.transaction_id` comes from
`matrix_event_txns`, which `/send` fills, and only the sending device sees it.

`POST /v3/search` (`client/search.rs`) searches message bodies, room names and
topics with PostgreSQL full text search. `matrix_event_search` holds one
`tsvector` row per `content.body`, `content.name` or `content.topic` of an
`m.room.message`, `m.room.name` or `m.room.topic` event; triggers on
`matrix_events` fill it on insert and drop the rows of an event that is
redacted, rejected, soft-failed or an outlier, so encrypted events are never
indexed and the persist pipeline does not know the index exists. A search
covers the rooms the caller is, or was, joined to; history visibility, ignored
users and the filter's senders and types are applied per event after the
database read, and `next_batch` is a cursor on (rank, stream ordering).

An ignored user's non-state events (not the viewer's own, not server notices) are
left out of timelines, `/messages`, `/context` and `/event` (`ignored_users.rs`),
and the list is read once per request. When the list changed since the client's
position, every joined room is sent afresh as a `limited` timeline. The helpers
for ignored invites, typing, receipts and presence are there for those sections
when they are built.

With `lazy_load_members`, a room's `state` keeps only the `m.room.member`
events of the timeline's senders and of the user; unless the filter sets
`include_redundant_members`, a member the device was already sent is left out,
as recorded in the UNLOGGED `matrix_lazy_members_sent`, which an initial or
`full_state` sync clears. The member events of the summary's `m.heroes` are
in the `state` too (once per device, unless already in the timeline or state).
A room's `state` also holds the changes made by events the timeline filter
skipped. Every room sent whole, or whose memberships or
name changed since `since`, carries a `summary`: the joined and invited counts
and, while the room has no name or canonical alias, up to five `m.heroes`
(joined or invited first, oldest membership first).

### Membership through the state API

`PUT /v3/rooms/{roomId}/state/m.room.member/{userId}` acts as the membership
endpoints (`client/state/member.rs` calls into `client/membership.rs`), picked
by the body's `membership`: `invite` invites (a remote user's invite is
countersigned first), `ban` bans, `leave` of the caller leaves, `leave` of
another user kicks (or unbans a banned user), `join` of the caller joins a
room this server is in, `knock` of the caller knocks on a room this server is
in. The answer is `{event_id}`. `reason` and the other body
keys go into the event content. A `membership` that is missing, not a string or
not one of the five is 400 `M_BAD_JSON`; a state key that is no user ID is 400
`M_INVALID_PARAM`. `join` or `knock` for another user, a `join` or `knock`
of a room this server is not in and a `join` that has to go through another
server are 403 `M_FORBIDDEN`; so is whatever the auth rules or the
membership endpoints refuse. A caller's own join with only `displayname` and
`avatar_url` changed is still written as given. Suspension (`deny_if_suspended`)
applies; the join rate limit does not (the route has none).

### Sending and state conformance

A transaction ID is scoped to the device and the endpoint path (`matrix_event_txns.scope`: `send/<room>/<type>`, `redact/<room>/<target>`), so one ID in two rooms is two events. A state event over 65536 bytes is 413 `M_TOO_LARGE`, as on `/send`. A state PUT that repeats the current content from the current event's sender sends nothing and answers that event's ID. `m.room.create` through the state API is 400 `M_BAD_JSON` (`client/state/guard.rs`). Content a client sends (send, state, join, server notices, createRoom's `creation_content`, `initial_state` and override) holding a float or an integer outside ±(2^53 − 1) is 400 `M_BAD_JSON`; malformed `m.room.power_levels` (state PUT, createRoom's override) are too, and a v12 creator in their `users` is 400 `M_INVALID_PARAM` (`client/content.rs`). Inbound federation events keep their own checks.

### Room summary

`GET /_matrix/client/v1/room_summary/{roomIdOrAlias}` (`client/rooms/room_summary.rs`;
also at `unstable/im.nheko.summary/rooms/{roomIdOrAlias}/summary`) previews one
room, with the fields and visibility rules of `/hierarchy` plus the caller's
`membership`. It requires an access token (the spec allows anonymous requests).
Aliases resolve as for a join. A room this server is not in is asked of the
`via` servers over the federation hierarchy, and is also shown to a user
invited to it. Unknown and hidden rooms are 404 `M_NOT_FOUND`.

### Knocking

`POST /v3/knock/{roomIdOrAlias}` (`client/membership/knock.rs`; optional
`reason`; `via` and `server_name` query parameters; answer `{room_id}`) asks to
join a room whose join rule is `knock` or `knock_restricted`. It is rate
limited like a join and refused for a suspended account. A room this server is
in gets a knock event built for the caller (with their display name and
avatar) and persisted, so the auth rules decide it: a room that takes no
knocks, and a caller who is banned, invited or joined already, are 403
`M_FORBIDDEN`. An alias is resolved as for a join. A room this server is not
in is knocked on through `federation/knocks/remote.rs`: the servers of `via`,
the alias's and the room ID's are tried in turn with `make_knock` (offering
the supported `ver`s), then the signed knock goes by `send_knock`. A 403 or an
unsupported room version ends the attempt; when no server takes the knock the
answer is 404 `M_NOT_FOUND`. That knock is stored as an outlier and the
server's stripped `knock_room_state` in `matrix_knock_room_state` (with the
server that took the knock).

`/sync` lists a room whose membership is `knock` (and whose knock event is
after the client's position) in `rooms.knock.{roomId}.knock_state.events`:
the create, join rules, name, avatar, canonical alias, encryption and topic
events as stripped state, then the knock's own member event (for a remote
room, the stored `knock_room_state` plus the knock). An accepted knock (an
invite) moves to `rooms.invite`, a denied one (a kick) and a rescinded one to
`rooms.leave`. Rescinding is `POST /v3/rooms/{roomId}/leave`; for a room this
server is not in, the server that took the knock is asked for
`make_leave`/`send_leave` (as for a rejected invite), and when it cannot be
reached the knock is ended here alone. Accepting is `/invite`, denying `/kick`.

### End-to-end encryption

The server stores and relays keys and never decrypts. It holds device keys,
one-time and fallback keys, cross-signing keys, key backups and to-device
messages, and tracks device-list changes for `/sync` and federation. Message
content of an encrypted room is opaque to it.

### Typing, receipts and presence

Typing notifications, read receipts and presence are implemented, locally and
over federation. `MATRIX_PRESENCE` turns presence off: the server then
neither stores nor sends presence and `/sync` carries no `presence` section.
Typing and receipts are unaffected.

### Devices

`GET /v3/devices`, `GET`/`PUT`/`DELETE /v3/devices/{deviceId}` and
`POST /v3/delete_devices` manage the caller's own devices; another account's
device is 404. A changed display name is a device-list change. Deleting needs
UIA with `m.login.password`; an account with no password (OAuth sign-in only)
gets a 401 with the flows and a `msg` pointing to the account management page.
Every deletion, and `/logout` and `/logout/all`, goes through
`delete_device_fully` (`src/matrix/e2ee/devices.rs`): it revokes the device's
token, deletes its keys, to-device inbox and pushers (foreign keys cascade) and
records a device-list change. Application services with `io.element.msc4190`
skip UIA and may create devices (see "Application services").

### Account events

The adapter's `on_account_event` (`src/protocols/matrix.rs`) names every
`AccountEvent`; the work is in `src/matrix/account_events.rs`.

- **Profile change** (display name or avatar): the `matrix.profile_fanout` job
  sends a new `m.room.member` join event with the current `displayname` and
  `avatar_url` to each joined room, 20 rooms per run, and enqueues the next run
  for the rest. A room that already shows the profile is skipped. The avatar
  sync queues one too when it changes the `mxc://`.
- **Suspended / unsuspended**: sets / clears `matrix_accounts.suspended_at`.
- **Deactivated**: the `matrix.depart` job leaves every joined room, rejects
  every invite, deletes every device with its keys and token, and sets
  `matrix_accounts.deactivated_at`. **Reactivated** clears `deactivated_at`
  and rejoins nothing.
- **Deleted**: as deactivated, plus `erased = true` and deleting the
  `matrix_profiles` row. The leave events carry no `displayname` or
  `avatar_url`. The job can run twice; the second run finds nothing to do.
- **Registered** and **PasswordChanged**: nothing.

### Pushers

`POST /v3/pushers/set` and `GET /v3/pushers` store and list an account's
pushers in `matrix_pushers`; sending to the gateways is a separate job that
reads the table. Kind `http` needs an HTTPS `data.url` ending in
`/_matrix/push/v1/notify`. Kind `email` is accepted and stored, but nothing
sends to it. A pusher belongs to the device that registered it and is deleted
with that device.

### Reports

Users report an event (`POST /_matrix/client/v3/rooms/{roomId}/report/{eventId}`),
a room (`.../rooms/{roomId}/report`) or a user (`.../users/{userId}/report`).
The reports are stored in `matrix_reports`, beside the fedi `reports` (whose
target must be a local account row, which a Matrix event, room or user need not
have), together with a snapshot of the reported event's PDU, and appear in the
admin report listing under `matrix_reports`, labelled "Matrix", with the
event's body unless it is encrypted. An event that is unknown, redacted or not
visible to the reporter is a 404, as is a room that is private and one the
reporter was never in. Reports are limited per user by the `matrix_report`
rate-limit bucket.

### Suspension, locking and whois

`WiredBE`'s moderation states carry over to Matrix, read from the `users` row:

- **Suspended** (`users.suspended_at`, set by a suspension or an admin
  deactivation): the account still authenticates, `MatrixUser.suspended` is
  true, and the endpoints the spec forbids answer 403 `M_USER_SUSPENDED`
  through `deny_if_suspended`: sending (`/send`), state changes, invites, kick,
  ban and unban, joins, room creation and upgrade, profile changes, alias
  creation and removal and media upload. Reading, `/sync`, leaving (which
  also rejects an invite), forgetting, logout and redacting the account's own
  events stay allowed; redacting another's is refused.
- **Locked** (`users.disabled_at`, the admin "disable" that only takes the owner's
  sign-in away): every endpoint but `/logout` and `/logout/all` answers 401
  `M_USER_LOCKED` with `soft_logout: true`. Tokens are not revoked.
  A deactivated Matrix account or a deletion under way is
  `M_USER_DEACTIVATED`, whatever else is set.

`GET /_matrix/client/v3/admin/whois/{userId}` is for the user themself or a
`WiredBE` admin (`users.is_admin`), and lists the devices of a local user with
the last-seen address, time and user agent of each.

### Big rooms

Large rooms are a normal case:

- Joins are partial-state: `join_remote` asks for `omit_members=true`. When the
  resident server leaves the members out, the join returns at once, the room is
  marked `partial_state` with the answer's `servers_in_room`, and a
  `matrix.partial_state_resync` job on `matrix_background` fetches the missing
  members (one resync per room, bounded by `MATRIX_STATE_RES_CONCURRENCY`,
  retried with backoff). Meanwhile sending and `/sync` work, `/members` and
  `/joined_members` wait up to 30 s for the resync, events that fail auth for
  want of members are held and reprocessed afterwards, and federation fan-out
  goes to `servers_in_room` as well as the joined servers. Inbound
  `make_join`/`send_join` for the room are answered 404.
- A local user's join is made here only when a local user is joined, the state
  is complete and the caller's invite is not an outlier (or the caller is joined
  already); a room nobody is joined to, with a local user's invite, counts too.
  Otherwise it goes through another server (`via`, the inviter's, a partial
  room's, the alias's, the room ID's). Rejecting another server's invite follows
  the same rule, through the inviting server
  (`client/membership/residency.rs`).
- `MATRIX_MAX_JOIN_MEMBERS` caps the member count of a room a local user may
  join; a join above the cap is refused.
- State resolution and backfill run as jobs with limited concurrency, never
  inside a request or a persist transaction.

### Jump to date

`GET /_matrix/client/v1/rooms/{roomId}/timestamp_to_event?ts=&dir=f|b` answers
`{event_id, origin_server_ts}` of the event nearest `ts` that the caller may see
(`dir=f`: the first at or after it; `dir=b`: the last at or before it). The
caller must be joined, have been joined, or the room must be world-readable
(403 `M_FORBIDDEN` otherwise); no such event is 404 `M_NOT_FOUND`. The lookup
is local first. It also asks the room's other servers (at most three, 20 s) when
there is no local answer, or when an event stamped at or after `ts` (`dir=f`) or
after the answer (`dir=b`) is missing a prev event, so that the history in the
gap may hold a nearer one. The event the first server names is fetched, verified
and stored as a backfilled event (`federation/backfill/lookup.rs`), so that
`/context` and `/messages` work from it, and the local lookup is run again, so
history visibility and ignored users apply to it. With federation off it is a
local lookup.

`GET /_matrix/federation/v1/timestamp_to_event/{roomId}?ts=&dir=` answers the
same pair for a server with a member in the room, or any server when the room is
world-readable (403 otherwise, or for an ACL-denied server). An event the server
may only see redacted is skipped, so the answer is always one it can fetch.

## 3. Module map

`src/protocols/matrix.rs` is the adapter façade (decision 18): the
`ProtocolAdapter` implementation, the identity scheme and the claim. It holds
no Matrix logic; that lives in `src/matrix/`.

```text
src/
  protocols/matrix.rs     # adapter façade
  matrix.rs               # declares the submodules below; the router's conventions
  matrix/
    error.rs              # MatrixError: {"errcode", "error", ...}
    json.rs               # MatrixJson, the request-body extractor
    auth.rs               # MatrixUser / MaybeMatrixUser, the access-token extractors
    cors.rs               # the spec's CORS layer and 204 preflight
    detach.rs             # state-changing requests run to completion after a disconnect or timeout
    account_events.rs     # reacting to WiredBE account events: profile fan-out, suspension flag, departure (deactivate / delete)
    cross_signing_reset.rs # POST /api/v1/wired/matrix/cross_signing_reset: WiredFE approves a key reset (matrix_cross_signing_reset_approvals)
    uia.rs                # user-interactive auth sessions (matrix_uia_sessions) and stages
    synapse_admin.rs      # /_synapse/admin/v1/register: shared-secret registration (matrix_register_nonces); send_server_notice
    server_notices.rs     # server notices: the system account, per-user notice rooms (matrix_server_notice_rooms)
    appservice.rs         # application services: registration files, the registry, namespace checks
    appservice/           # their accounts; interest, event and ephemeral queueing, transaction delivery (matrix_appservice_outbox); user/alias queries, ping; e2ee (to-device, MSC3202)
    filter.rs             # client filters: parse (id or inline), match, limit, event_fields
    client.rs             # composes the client routers
    client/<area>.rs      # one router per client-API area
    federation.rs         # composes the federation routers
    federation/<area>.rs  # one router per federation area
    keys_server.rs        # /_matrix/key: own signing keys, notary over matrix_server_keys
    media/                # upload, download, thumbnails, remote media
    events/               # graph storage, builder, persist pipeline
    room_version.rs       # room versions 3-12, event and room IDs
    signing.rs            # canonical JSON, hashing, redaction, signing (ruma)
    state/                # state groups, auth, resolution
    telemetry.rs          # structured log lines of the event pipeline (target wired::matrix)
    e2ee/                 # device keys, one-time keys, cross-signing, backup
    push/                 # push rules, pushers, push evaluation
    sync/                 # /sync assembly and tokens
    ignored_users.rs      # the m.ignored_user_list: hides ignored senders from sync, /messages, /context, /event
    ephemeral/            # presence, typing (receipts to follow)
  models/matrix_*.rs      # database access, one file per table family
tests/api/
  matrix.rs               # test root: declares the area modules
  matrix/<area>.rs        # one module per area
```

- **`client/<area>.rs`.** One file and one `router() -> Router<AppState>` per
  client-API area (login, rooms, profile, account data, and so on). The
  adapter's client routes are the merge of these. An area that needs a rate
  limiter takes `&AppState` in `router(state)`.
- **`federation/<area>.rs`.** The same shape for server-server endpoints. Each
  federation request is authenticated with `X-Matrix` before its handler runs.
- **`federation/joins.rs`.** Inbound joins to rooms hosted here.
  `GET /v1/make_join/{roomId}/{userId}` answers an unsigned join template (not
  stored); a restricted room gets a local user with invite power as
  `join_authorised_via_users_server`, whether or not the room was created
  here (the first local joined user who is a creator under the room version's
  rules, or has at least the `invite` power level). While the room's state is
  still partial here, `make_join` and `send_join` answer 404 `M_NOT_FOUND`
  ("Unable to handle /make_join right now; this server is not fully joined."),
  as Synapse does, so the joiner tries another server. `PUT /v2/send_join/{roomId}/{eventId}`
  verifies the signed join (hash, signatures, a user of the origin), adds our
  signature to a restricted join, persists it through `persist_event`, and
  streams `{state, auth_chain, event, origin, members_omitted,
  servers_in_room}` a page of events at a time. `omit_members=true` leaves the
  member events out of `state` except the joiner's own, the join's auth events
  and, in a room without a name or alias, five heroes. The persisted join (and
  the leave of `PUT /v2/send_leave`) is sent on behalf of its origin, as
  Synapse's `send_on_behalf_of`: `persist_event` gets
  `Dispatch::OnBehalfOfSender`, and the fan-out queues it for every server in
  the room except the origin and this server. `PUT /v1/send_join` and
  `PUT /v1/send_leave` run the same handlers and wrap the 200 body as
  `[200, {...}]` (`federation/v1_wrap.rs`; Synapse still serves them, and the
  `v1` join never omits members). Our own join made through a
  remote resident server (`remote_join`) is persisted with `Dispatch::Withheld`
  and not queued: the resident server sends it. A leave made through a remote
  `make_leave` to reject an invite is an outlier and is not sent either.
- **`federation/knocks.rs`.** Inbound knocks on rooms hosted here.
  `GET /v1/make_knock/{roomId}/{userId}?ver=` answers `{room_version, event}`
  with an unsigned `m.room.member` `membership: knock` template (not stored),
  built like a `make_join` one: a denied origin (ACL), a user of another
  server and a room version the caller does not offer (400
  `M_INCOMPATIBLE_ROOM_VERSION`) are refused, and so is a room whose join rule
  is not `knock` or `knock_restricted`, or a user the auth rules keep out
  (banned, invited or joined), with 403 `M_FORBIDDEN`.
  `PUT /v1/send_knock/{roomId}/{eventId}` checks the event like `send_join`
  does (room, event ID, a knock of a user of the origin, hash, signatures; 400
  `M_INVALID_PARAM` for a join, leave, invite, message or non-state event),
  runs the auth rules (403), persists it with `Dispatch::OnBehalfOfSender` so
  the fan-out queues it for every server in the room but the origin, and
  answers `{knock_room_state}`: the room's `m.room.create`, `join_rules`,
  `name`, `avatar`, `canonical_alias`, `encryption` and `topic` events as full
  PDUs (MSC4311). The persist wakes the room's local members' `/sync`, where
  the knock is a member event of the timeline. The checks are those of
  `joins/verify.rs` (`check_knock`), which `joins` shares.
- **`federation/knocks/remote.rs`.** Our own users' knocks on rooms on other
  servers (`knock_remote`): `make_knock`, sign (`sign_leave`), `send_knock`,
  then the outlier knock event, the membership and the stripped
  `knock_room_state` are stored together in one transaction and the user's
  `/sync` is woken.
- **`federation/invites.rs`.** Inbound invites of local users.
  `PUT /v2/invite/{roomId}/{eventId}` refuses a denied origin, an unsupported
  room version (400 `M_INCOMPATIBLE_ROOM_VERSION`), an event that is not an
  invite of a local user by a user of the origin with the right ID, hash and
  signature (400), an unknown or deactivated invitee, a user already in the
  room or banned, and an ignored inviter (403). It adds our signature, stores
  the invite as an outlier, sets the invitee's membership to `invite`, keeps
  the stripped `invite_room_state` in `matrix_invite_room_state` for `/sync`,
  wakes the invitee and answers `{event}`. Outbound invites
  (`client/membership/remote_invite.rs`) send `invite_room_state` as full PDUs
  in every room version (MSC4311): the room's `m.room.create`, `join_rules`,
  `name`, `avatar`, `canonical_alias`, `encryption` and `topic` events and the
  inviter's member event.
- **`federation/backfill.rs`.** Inbound `GET /v1/backfill/{roomId}` and
  `GET /v1/timestamp_to_event/{roomId}`. Outbound `backfill_room` (older events
  from the room's other servers, persisted as backfilled) and
  `pull_event_for_timestamp` (the one event a server names for a timestamp).
  A prev stored only as an outlier counts as missing; an outlier that arrives
  backfilled is promoted to a negative stream position. A backwards `/messages`
  page that is not full or skips depths backfills from the holes nearest its
  start, then is read again, as Synapse does.
- **`federation/hierarchy.rs`.** Space trees across servers. Inbound
  `GET /v1/hierarchy/{roomId}?suggested_only=` answers `{room, children,
  inaccessible_children}` for one room, with the summaries of the client
  hierarchy endpoint; a server sees a public, knockable or world-readable
  room, one it has a member joined or invited in, and a restricted room when it
  has a joined member in one of the allowed rooms (by our state), and anything
  else is 404. The client walk is depth-first. Outbound
  `fetch_remote_hierarchy(state, room_id, via)` is what the client walk calls
  for a child this server is not in: it asks the `via` servers (then the room
  ID's server), merges the answer's room and children into the walk, and keeps
  answers for five minutes (`FederationClient::hierarchy_cache`). A failure to
  get any answer is kept too, but a refusal (4xx) is asked again.
  A remote restricted room is shown to a user who is joined to one of its
  `allowed_room_ids`, by our copy of that room.
- **`federation/remote_join/restricted.rs`.** A resident server that answers
  `make_join` or `send_join` with `M_UNABLE_TO_AUTHORISE_JOIN` or
  `M_UNABLE_TO_GRANT_JOIN` is skipped, and the servers of the allowed rooms
  the user is in (learned from that server's hierarchy) are tried next. A user
  in none of the allowed rooms is told 403 `M_FORBIDDEN`.
- **`federation/resolve.rs`.** Outbound only: turns a server name into a
  `Destination` (host, port, `Host` header, TLS name) by the spec's
  "Resolving server names" steps. DNS and the well-known fetch are traits so
  tests inject answers; the production DNS client uses the system resolver
  (`/etc/resolv.conf`, `/etc/hosts`), falling back to Google Public DNS only
  if that configuration cannot be read; the fetch goes through `HttpClient`,
  so its SSRF guard applies, and so does every address a name resolves to.
  Well-known outcomes are cached in memory (24 h by default, 48 h at most, errors 1 h).
- **`federation/keyring.rs`.** Outbound only: `KeyRing::get(server, key_id,
  minimum_valid_until_ts)` returns a remote server's ed25519 public key from
  `matrix_server_keys`, else fetches the origin's `/_matrix/key/v2/server`
  (self-signature checked), else asks each `MATRIX_TRUSTED_KEY_SERVERS` notary (both
  the notary's and the origin's signature must verify). Concurrent fetches for
  one server share a request; a failed fetch is remembered for 60 s. It is
  `MatrixState::key_ring`. A destination found through an SRV record is
  connected to by its target name, so its certificate is checked against the
  target, not the delegated server name.
- **`federation/sender.rs`.** Outbound transactions. `Sender::queue_pdu` and
  `Sender::queue_edu` insert rows into `matrix_federation_outbox` (a PDU row
  holds the event ID, an EDU row the EDU) and enqueue one de-duplicated
  `matrix.federation_send` job per destination on `matrix_federation_out`. The
  job holds a permit of `MatrixState::federation_permits`
  (`MATRIX_FEDERATION_CONCURRENCY`), then loops: it waits out the client's
  back-off for the destination, drops EDUs older than an hour, sends up to 50
  PDUs and 100 EDUs as `PUT /v1/send/{txnId}` (`<ms>-<random>`), and deletes
  the rows on an answer. A PDU the destination refuses is logged, not retried;
  a failure keeps the rows and the job runs again when the back-off ends.
  Before a failure counts, the transaction `PUT` is tried again within the job
  (`FederationClient::put_json_retrying`): a refused or broken connection, a
  timeout, a DNS or TLS failure or a `5xx` is retried after 2, 4, 8, 16 and 32 s
  (`SEND_RETRY_DELAYS`, fixed constants, 62 s in all, as Synapse's
  `long_retries`), a `4xx` is not, and only the final failure puts the
  destination into back-off, so one that restarts for seconds is sent to as soon
  as it is up. Queued EDUs stay through the retries and a catch-up switch (it
  drops PDU rows only) and expire after an hour. Any request from a
  destination that passes `X-Matrix` verification (`federation/auth.rs`) ends
  its back-off and makes its send job due now (`Sender::destination_is_up`,
  Synapse's `notify_remote_server_up`); a catch-up destination stays in
  catch-up mode. At startup (`sender::resume_pending`, before the job worker
  starts) every destination with rows in `matrix_federation_outbox` gets a send
  job, still honouring its back-off, and a send job a stopped process left
  `executing` is released at once instead of after the stuck-job sweep. A
  destination failing for over an hour, or holding over 500 queued PDUs, is
  switched to catch-up mode (`matrix_destinations.mode`): its PDU rows are
  dropped and no more are queued (`queued_dropped` is logged). Each successful
  send records the newest event per room in `matrix_destination_rooms`; when
  the destination answers again, `Sender::catch_up` sends only the room's
  forward extremities sent by this server that are newer than that (50 per
  transaction), and the destination returns to normal mode.
  The persist pipeline's fan-out queues a live event sent by a local user for
  the room's other servers; an event that came through `send_join` or
  `send_leave` is queued for all of them but its origin, and one marked
  `Dispatch::Withheld` is not queued. The room's `m.room.server_acl` plays no
  part in choosing destinations (PDUs, typing and receipt EDUs): ACLs are
  enforced on receipt only, so a denied server that is still joined is sent the
  room's events, the ACL event included, as in Synapse.
- **`federation/auth.rs`.** `X-Matrix` signing and verification.
  `sign_request(key, method, uri, destination, content)` makes the header of an
  outbound request. `FederationOrigin` (the caller's server name) and
  `FederationRequest<T>` (the caller and the JSON body) verify an inbound one
  through the `KeyRing`; both consume the body, so they come last in a handler,
  and a handler with a JSON body takes `FederationRequest<T>`. With
  `MATRIX_FEDERATION=false` they answer 403 `M_FORBIDDEN` before verifying; a
  bad or unknown signature is 401 `M_UNAUTHORIZED`, a wrong `destination` 403.
- **`federation/media.rs` and `media/remote.rs`.** Media between servers.
  Inbound, `GET /_matrix/federation/v1/media/download/{mediaId}` and
  `/thumbnail/{mediaId}` answer a verified `X-Matrix` request for local media
  with `multipart/mixed`: a `{}` JSON part, then the bytes with their type.
  Outbound, a client's download or thumbnail of another server's `mxc://` URI
  fetches the file with `FederationClient::get_media` (capped at the upload
  limit; a `Location` part is followed with the SSRF-guarded `HttpClient`),
  stores it through the uploader and records it in `matrix_remote_media`.
  Requests for one file made together share one fetch (`Flights`). A file over
  the limit is 502 `M_TOO_LARGE`, an unreachable server 504 `M_UNKNOWN`.
  Thumbnails of remote images are made locally from the cached original. The
  The legacy, unauthenticated `/_matrix/media/v3/download` and
  `/thumbnail` serve local media only, a decision made on purpose: the spec
  deprecates them and lets a server refuse, and serving another server's
  media there would let an anonymous caller make this server fetch and cache
  any remote file. Complement tests that read *remote* media through the
  legacy routes (`TestMediaWithoutFileName`, `TestRemotePngThumbnail`) fail
  knowingly; the authenticated `/_matrix/client/v1/media` routes serve it.
  `GET /_matrix/media/v3/config` answers what `/_matrix/client/v1/media/config`
  does.
- **`media/reserve.rs`.** Asynchronous uploads (spec v1.7). `POST
  /_matrix/media/v1/create` reserves an `mxc://` URI in `matrix_media_pending`
  and answers `{content_uri, unused_expires_at}` (24 hours on); a user holds
  at most 5 unexpired reservations (429 `M_LIMIT_EXCEEDED`), and every create
  first deletes the lapsed ones. `PUT /_matrix/media/v3/upload/{serverName}/{mediaId}`
  stores the bytes once, for the reserving user only: 403 `M_FORBIDDEN` for
  another user, 409 `M_CANNOT_OVERWRITE_MEDIA` when already uploaded, 404 for
  an id nobody reserved or whose reservation lapsed. The same size limit as a
  plain upload applies, and a refused body leaves the reservation usable. A
  download or thumbnail of a live reservation with no bytes is 504
  `M_NOT_YET_UPLOADED` straight away; `timeout_ms` is accepted and not waited
  on.
- **`media/preview.rs`.** URL previews: `GET /_matrix/client/v1/media/preview_url`
  and the deprecated `GET /_matrix/media/v3/preview_url`, both authenticated and
  counted per user in the `matrix_preview_url` rate-limit bucket (10 per 60 s).
  The page is fetched and read by the rich media service that makes the
  fediverse link cards (`services/rich_media`; the cards are unchanged), over
  the SSRF-guarded `HttpClient` (so `HTTP_ALLOW_PRIVATE_HOSTS` applies, and a
  refused or unreachable page, an error status, an oversized page or a timeout
  is 502 `M_UNKNOWN`). The answer is the page's `og:*` tags with `og:title` and
  `og:description` falling back to `<title>` and the description meta tag. The
  `og:image` is downloaded through the same client (10 MiB at most, and
  `UPLOAD_LIMIT_BYTES`), stored in the content repository for the caller and
  answered as its `mxc://` URI with `og:image:type`, `og:image:width`,
  `og:image:height` (when the bytes decode) and `matrix:image:size`; an image
  that cannot be fetched is left out. A page that is not HTML, names no title
  or is on `RICH_MEDIA_IGNORE_HOSTS` answers `{}`. Answers are cached in
  `matrix_url_preview` for an hour per URL and hour-long bucket of `ts`
  (now when absent), errors are not. `MATRIX_URL_PREVIEWS=false` makes the
  endpoints 403 `M_FORBIDDEN` and the `m.preview_url` capability
  `{"enabled": false}`. A direct image URL is not previewed (`{}`).
- **`federation/transactions.rs`, `federation/edu.rs`.** `PUT
  /_matrix/federation/v1/send/{txnId}`. The body's `origin` must be the
  authenticated one (403), and more than 50 PDUs or 100 EDUs is 400. Each
  `(origin, txn_id)` is processed once: the answer is kept in
  `matrix_federation_txns` for 24 hours and a repeat gets it back, and an
  advisory lock per origin runs one transaction of an origin at a time. PDUs
  go to the `PduHandler` and EDUs to the `EduHandlers` registry (one handler
  per type in `federation/edu/`, unknown types ignored; each is given the
  `AppState`); both are `MatrixState::inbound`. The answer is `200 {"pdus":
  {event_id: {} | {error}}}` even when some PDUs failed; as in Synapse, only
  a PDU that fails the server ACL, the format or the signatures gets
  `{error}`, every later ending (rejected, soft-failed, missing prevs or auth
  events) gets `{}`, and a PDU of a room this server is not in, or of an
  unsupported room version, is left out. `edu/typing.rs` and
  `edu/receipt.rs` do both directions: a local user's typing and public
  `m.read` receipts are queued as EDUs for the room's other servers
  (`m.read.private` never leaves), and inbound ones are stored (typing for 30
  seconds, receipts never backwards) for users on the origin who are joined,
  in rooms a local user is joined to; anything else is ignored and logged at
  debug.
  The PDU handler is `transactions/receive.rs`, which does the spec's checks
  on receipt of a PDU: the room must be known and joined by this server
  (else the PDU is left out of the answer); the format and signatures must fit the
  room version (a bad signature drops the PDU, a wrong content hash stores it
  redacted); missing prev events are fetched with one `get_missing_events`
  (`latest_events` is the PDU alone, `earliest_events` this server's forward
  extremities and the prevs it has, at most 10, persisted oldest first). If
  prevs of the pushed PDU are still missing after that, it is refused
  (`missing_prev_events`) with no state fetched, as Synapse's
  `on_receive_pdu` does. A fetched event with its own missing prevs gets the
  state at them at once, never another `get_missing_events`: `state_ids`,
  then `/event` or `state`, and the missing prev itself, persisted as
  outliers, with the resolved state used as the state before the fetched
  event. Fetched events that are malformed for the room version are dropped,
  and one that cannot be persisted is left out. An event of that state that
  cannot be fetched alone, or whose auth events are not stored, is left out
  too, and the auth rules judge the fetched event on the rest. The fetched
  event is refused when the state itself cannot be fetched.
  `/sync` marks a room `limited` when an event in its range follows a gap (a
  prev not stored as a live event), and starts the timeline at that event.
  Missing auth events are fetched with `event_auth`; then `persist_event`
  rejects or soft-fails as needed. PDUs of one room are handled one at a time, and each
  is logged with `room_id`, `event_id`, `origin`, `outcome`, `reason` and
  `fetched`.
  The one PDU taken for a room this server is not in rescinds an invite
  (`receive/rescission.rs`): the `leave` of a local invitee, sent by the
  inviter, with the invite among its `auth_events`. It is stored as an
  outlier, the membership becomes `leave` and `/sync` moves the room from
  `rooms.invite` to `rooms.leave`.
- **`events/`.** The event graph: storage of PDUs and their edges, the builder
  that makes and signs a local event, and the persist pipeline every event
  goes through, local or remote (checks, auth, soft failure, storage).
  `events/client_format.rs` turns a stored PDU into the client forms (client
  event, sync event, stripped state), applying the room version's redaction.
- **`state/`.** State groups (the state of a room at an event, stored as
  deltas), authorization of an event against state, and the calls into
  `ruma::state_res`.
- **`e2ee/`, `push/`, `sync/`.** As named. `sync/` reads what the others
  store.
- **`cross_signing_reset.rs`.** `POST /api/v1/wired/matrix/cross_signing_reset`,
  a Wired extension mounted by the adapter only while `matrix` is enabled. A
  Matrix client signed in through OAuth cannot pass password UIA, so it sends
  the user to `{FRONTEND_BASE_URL}/matrix/account` (action
  `org.matrix.cross_signing_reset`) and `WiredFE` calls this route with a
  `write` token. The account needs a Matrix identity (404 otherwise), and an
  account with two-factor auth sends a current TOTP code as `mfa_code`. It
  upserts a `matrix_cross_signing_reset_approvals` row ending 10 minutes on
  and answers `{"expires_at"}`; `/keys/device_signing/upload` skips UIA while
  the row is live and deletes it with the first replacement.
- **`ephemeral/`.** Data that describes a moment, not a room's history.
  `ephemeral/presence.rs` keeps one `matrix_presence` row per user: `/sync`
  and `PUT /presence/{userId}/status` write it, a `matrix_background` job
  every 30 seconds moves an `online` user idle for 5 minutes to `unavailable`
  and one with no sync for 30 seconds to `offline`, and `presence_since` reads
  the changes of the users who share a room. `on_presence_changed` queues an
  `m.presence` EDU for every server sharing a room with the user. A change
  of state or `status_msg` (an explicit set, a `set_presence` that changes
  the state, or a sweep timeout) is queued at once; only an update that
  changes nothing but activity is coalesced to at most one per user per
  destination per 30 seconds (`matrix_presence_outbound`, whose window runs
  from the last EDU sent; such an update inside the window waits and the
  sweep flushes it). A queued EDU is replaced by a newer state. Inbound `m.presence` EDUs
  (`federation/edu/presence.rs`) are stored in `matrix_presence` for users on
  the origin who share a room with a local user, and wake those users; the
  sweep leaves remote users alone. `ephemeral/typing.rs` keeps one
  `matrix_typing` row per typing user (an `UNLOGGED` table whose `stream_id`
  is the typing stream position): `PUT /rooms/{roomId}/typing/{userId}`
  writes it, `typing_since` reads the rooms' typers for `/sync`, expired rows
  are filtered at read time and swept every minute on `matrix_background`, and
  `on_typing_changed` sends a local user's typing to the other servers.
  `ephemeral/receipts.rs`'s `on_receipt` does the same for public receipts.
- **Tables** are prefixed `matrix_` (decision 18). The main table is
  `matrix_accounts`, one row per local account on the protocol. Models live in
  `src/models/matrix_*.rs`, one file per table family, and are the only code
  that writes SQL against those tables.
- **Integration tests** live in `tests/api/matrix.rs` with one module per area
  in `tests/api/matrix/<area>.rs`. Unit tests sit at the bottom of the file
  they test, as everywhere else.

## 4. Conventions

### Errors

Matrix endpoints answer Matrix errors, `{"errcode": "M_...", "error": "..."}`,
through `MatrixError`. They never use `AppError`'s shape. A handler under
`/_matrix` returns `Result<T, MatrixError>`, and anything that fails inside it
is converted to a `MatrixError` with the spec's errcode (`M_FORBIDDEN`,
`M_NOT_FOUND`, `M_UNKNOWN`, `M_LIMIT_EXCEEDED` with `retry_after_ms`, and so
on). An unknown path under `/_matrix`, in a known family or not, answers 404
`M_UNRECOGNIZED` and a wrong method 405 `M_UNRECOGNIZED`; both are the Matrix
router's answers, not the app's (`src/matrix/aliases.rs` holds the catch-all).
`/_matrix/client/r0/...` is an alias of `/_matrix/client/v3/...`: the same
handlers, reached by rewriting the path; `v1` has no alias. `From<AppError>` turns database and internal failures into a 500
`M_UNKNOWN` that never carries the cause.

### CORS

Every `/_matrix` route carries the spec's CORS headers
(`Access-Control-Allow-Origin: *`, `Access-Control-Allow-Methods`,
`Access-Control-Allow-Headers`), and answers an `OPTIONS` preflight with 204, on
success and on error alike. The layer is applied once to the whole `/_matrix`
tree, so a new route cannot miss it. The application-wide CORS policy skips
`/_matrix` paths, so it never answers a Matrix preflight.

### Disconnects and timeouts

A `/_matrix` or `/_synapse` request other than `GET`, `HEAD` or `OPTIONS` runs
in its own task (`src/matrix/detach.rs`), so it completes, as in Synapse, when
the client disconnects or the request times out with 408. `GET`s are cancelled.

### Request bodies

Request bodies go through the `MatrixJson` extractor, never `axum::Json`.
Malformed or missing JSON answers `M_NOT_JSON`, a body of the wrong shape
`M_BAD_JSON`, in the Matrix error shape.

### Users and tables

`users` holds local accounts only (decision 18's `users` rule). Remote Matrix
users, remote rooms and remote servers live in `matrix_` tables and never get
a `users` row. A Matrix user ID is the identifier of a local account on the
protocol, `@localpart:MATRIX_SERVER_NAME`. The localpart lives in
`matrix_accounts` (`src/models/matrix_account.rs`), with `deactivated_at` and
`erased`; it is lowercase `a-z 0-9 . _ = - / +`, and the full ID is at most
255 bytes. Its URI form is `matrix:u/<localpart>:<server_name>`.

### Jobs

Network work runs as jobs, never in a request handler or a persist
transaction. Two queues carry it:

- `matrix_federation_out`: sending transactions, EDUs and invites to other
  servers, with per-destination ordering and backoff;
- `matrix_background`: everything else that talks to the network or is heavy:
  state resolution, backfill, partial-state completion, remote key and media
  fetches.

A job's concurrency is limited by its queue. A job is idempotent: it can run
twice and the second run changes nothing.

### Logging

Federation and persist decisions log structured `tracing` fields, not
formatted strings. The fields are `room_id`, `event_id`, `origin`,
`destination`, `outcome` and `reason`; use the ones that apply. An event that
is rejected, soft-failed or dropped logs `outcome` and `reason`. Access
tokens, signing keys and the content of encrypted events are never logged.
The names and the lines that use them are in "Logs" below.

### Logs

Every outcome of the event pipeline (`compute_context`, `check_event`,
`resolve_state`, `persist_event`) is one `tracing` line with the target
`wired::matrix`. The lines are emitted by the helpers in
`src/matrix/telemetry.rs`, never by ad-hoc `tracing` calls, so the field names
below stay fixed and a log reader can group and count them. The line's kind is
its message (`event_persisted`, `state_resolved`, ...). Event content, access
tokens and keys are never logged: the helpers take no parameter to carry them.
`check_event` and `compute_context` do not log themselves; `persist_event`
logs their verdicts.

| Message | Level | Fields |
|---|---|---|
| `event_persisted` | info for `accepted`, warn for `rejected` and `soft_failed`, debug for `duplicate` | `room_id`, `event_id`, `event_type`, `sender`, `origin`, `outcome`, `reason`, `elapsed_ms` |
| `state_resolved` | info | `room_id`, `inputs`, `conflicted`, `elapsed_ms` |
| `state_resolution_failed` | warn | `room_id`, `inputs`, `conflicted`, `elapsed_ms`, `error` |
| `missing_prev_state` | info | `room_id`, `event_id`, `missing` |
| `wakeup_failed` | warn | `room_id`, `event_id`, `error` |

The fields:

- `room_id`, `event_id`, `event_type`, `sender`: the room, event, event type
  and sending user ID, as in the PDU.
- `origin`: the server the event came from. Until federation passes the
  delivering server, it is the server part of `sender`.
- `outcome`: `accepted`, `rejected`, `soft_failed` or `duplicate`. A
  `duplicate` is an event that was already stored; nothing changed.
- `reason`: why an event is `rejected` or `soft_failed`; an empty string
  otherwise.
- `elapsed_ms`: whole milliseconds the step took. For `event_persisted` it
  runs from the start of `persist_event`, including the duplicate check.
- `inputs`: the number of states a resolution merged; `conflicted`: the
  number of state keys they disagreed on.
- `missing`: the comma-separated IDs of the prev events that are unknown,
  outliers or without stored state.
- `error`: the text of the failure.

New code reuses these names and adds a helper to `telemetry.rs` instead of
logging inline. Federation will add `destination`, `txn_id` and similar the
same way: one name per meaning, `snake_case`, the same name in every line that
carries it.

### References

Spec citations in code and docs are paths into `../matrix-spec` (the checked
out specification), for example
`../matrix-spec/content/client-server-api/_index.md`. Synapse (`../synapse`)
is a read-only behavioural reference: read it to learn what the spec leaves
open, never copy its code.

### Adding to it

- A new client or federation endpoint goes in the `<area>.rs` file it
  belongs to, or in a new area file merged into `client.rs` or
  `federation.rs`, with a test in the matching `tests/api/matrix/<area>.rs`.
- A new table is `matrix_<name>`, with a model in `src/models/matrix_*.rs`
  and a migration from `sqlx migrate add`.
- A new setting is a `MATRIX_*` variable parsed in `src/config.rs` and
  documented in `.env.example` and the `README.md` table.
- A new event type or room-version rule goes through `events/` and `state/`,
  never around them.
