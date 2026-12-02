# Matrix application services

Part of [`MATRIX.md`](MATRIX.md), which also describes the delivery queue and
its retries.

`WiredBE` loads the registration files of application services (bridges and
bots), which may then use the client API and own their namespaces (below).

`MATRIX_APP_SERVICE_CONFIG_FILES` is a comma-separated list of file paths (so a
path cannot hold a comma); unset or empty means no application services. The
files are read once, at startup, and a change needs a restart. They are the
files Synapse loads through `app_service_config_files`, in YAML or JSON, with
the fields of the "Registration" section of
`../matrix-spec/content/application-service-api.md`:

| Field | Notes |
|---|---|
| `id`, `as_token`, `hs_token` | required, non-empty strings, each unique across the files; the two tokens must differ |
| `url` | required: an `http`/`https` URL, or `null` for no pushes |
| `sender_localpart` | required: ASCII letters (either case), digits and `. _ = - / + ~` |
| `namespaces` | required mapping; `users`, `aliases` and `rooms` are optional lists of `{exclusive, regex}` |
| `rate_limited` | default `true` |
| `protocols` | optional list of strings |
| `receive_ephemeral`, `de.sorunome.msc2409.push_ephemeral`, `org.matrix.msc3202`, `io.element.msc4190` | optional booleans, default `false`; the two ephemeral flags are kept apart |

Other keys are ignored. A namespace regex must match the whole identifier
(Synapse only anchors the start), and is compiled by Rust's `regex` crate, which
has no look-around or backreferences. The service's own user,
`@sender_localpart:server_name`, is always in its user namespace, exclusively.
Where several entries of one list match, the first decides exclusivity.

A file that cannot be read or breaks a rule above stops the server with an
error naming the file. Tokens are never logged, and error messages do not quote
them.

To point a bridge at `WiredBE`:

1. Generate the registration with the bridge's own tool, giving the bridge
   `WiredBE`'s public URL as the homeserver address and `MATRIX_SERVER_NAME` as
   the homeserver domain.
2. Put the file where the `WiredBE` process can read it and nobody else
   unneeded can: it holds both tokens.
3. Add its path to `MATRIX_APP_SERVICE_CONFIG_FILES` (with `matrix` in
   `PROTOCOLS`) where the bridge's instructions say
   `app_service_config_files` in `homeserver.yaml`, and restart.

The registry is `MatrixState::app_services` (`src/matrix/appservice.rs`).

**Authentication.** A service's `as_token` works on every client endpoint that
takes an access token. It acts as the sender user (created on first use), or as
`?user_id=`, which must be the sender or in its user namespaces and must exist
(403 `M_FORBIDDEN` otherwise). `?device_id=` selects an existing device of that
user (400 `M_UNKNOWN_DEVICE` otherwise). Without it there is no device: key
upload and pushers answer 400 `M_MISSING_PARAM`, and `whoami` has no
`device_id`. `MatrixUser::app_service` marks such a request.

**Registration and login.** `POST /register` and `POST /login` take
`"type": "m.login.application_service"` with the `as_token`: no user-interactive
auth, no password or second factor, and registration works while closed.
`inhibit_login` is honoured. Names outside the service's namespaces, or
exclusive to another service, answer 400 `M_EXCLUSIVE`. With
`io.element.msc4190`, `/login` of that type and a `/register` without
`inhibit_login: true` answer 400 `M_APPSERVICE_LOGIN_UNSUPPORTED`.

**Its accounts** are internal `Application` accounts with the nickname
`as.<service>.<digest>`, no password or email, only a Matrix identity, and
`matrix_accounts.appservice_id` set. Like the instance actor they are left out
of WebFinger, `/users/{nick}`, search, directories and admin listings, and
nothing about them federates over `ActivityPub`.

**Exclusive namespaces.** Everyone else gets 400 `M_EXCLUSIVE` from `/register`,
`/register/available`, shared-secret registration, `PUT /directory/room/{alias}`
and `createRoom`'s `room_alias_name`. Fedi registration of a nickname whose
Matrix localpart is reserved fails as already taken.

**What is pushed.** A service with a `url` is sent transactions with
`Authorization: Bearer <hs_token>` and `{"events": [...]}` in client format
(no legacy unprefixed path). The `url` is exempt from the outbound SSRF guard,
so it may be on loopback or a private network; redirects are not followed.

- An event is pushed once it is accepted and live, local or remote (not an
  outlier, backfilled or soft-failed), when its sender or membership target is
  in the service's user namespaces, the room ID is in its room namespaces, a
  local or canonical alias of the room is in its alias namespaces, or a joined
  member is in its user namespaces. A federated invite, held as an outlier, is
  pushed too, with `unsigned.invite_room_state`, and not again if the event
  later arrives in a transaction.
- With `receive_ephemeral` the body also has the list `ephemeral`; with
  `de.sorunome.msc2409.push_ephemeral` it has the list as
  `de.sorunome.msc2409.ephemeral`; with both flags it has both keys. The list
  holds `m.typing` and public `m.receipt` (with `room_id`) of the rooms the
  service follows, and `m.presence` of users who share a room with a user of
  its namespaces. A waiting typing or presence item is replaced by a newer one.

**Encryption for bridges** (`src/matrix/appservice/e2ee.rs`).

- *To-device* (MSC2409, MSC4203). With either ephemeral flag, messages for
  users the service created and still has in its namespaces are sent under
  `de.sorunome.msc2409.to_device`, each with `to_user_id` and `to_device_id`.
  They leave the device's inbox when the service accepts the transaction.
  Accounts the service did not create keep theirs for `/sync`, even if a
  namespace matches them.
- *Key state* (`org.matrix.msc3202`). A transaction carries
  `org.matrix.msc3202.device_one_time_keys_count` (and the older
  `…device_one_time_key_counts`) as `{user: {device: {algorithm: count}}}` and
  `org.matrix.msc3202.device_unused_fallback_key_types` as
  `{user: {device: [algorithm]}}`, for the service's sender, its users in the
  rooms of the transaction's events and ephemeral data, and the to-device
  recipients. Counts travel only with a transaction; none is made for them.
- *Device lists* (`org.matrix.msc3202`).
  `org.matrix.msc3202.device_lists` is `{changed, left}`: users who changed a
  device or key, or newly share a room with a user of the service's namespaces,
  and those who stopped sharing any.
- *Devices* (`io.element.msc4190`). Acting as a user with `?user_id=`, `PUT
  /devices/{deviceId}` creates a missing device (201), and `DELETE
  /devices/{deviceId}` and `POST /delete_devices` need no UIA.
- *Cross-signing.* Any service replaces its user's keys through
  `/keys/device_signing/upload` without UIA.
- `?device_id=` makes `/keys/upload`, `/keys/claim` and `/sendToDevice` act as
  that device.

**User and alias queries** let a service create things lazily. Looking up a
local user that does not exist but is in a service's user namespaces (profile
`GET`s, federation `query/profile`, invites, local or federated) first calls
`GET {url}/_matrix/app/v1/users/{userId}`. Resolving a missing local alias in
its alias namespaces (`GET /directory/room/{alias}`, joins by alias, federation
`query/directory`) calls `GET {url}/_matrix/app/v1/rooms/{alias}`. On a 200 the
lookup is read again. Anything else, or no answer within 10 seconds, is "not
found". Existing users and aliases, every service's sender, services without a
`url` and `/register/available` cause no query.

**Ping.** `POST /_matrix/client/v1/appservice/{appserviceId}/ping` with that
service's `as_token` and an optional `transaction_id` posts it to
`{url}/_matrix/app/v1/ping` and answers `{"duration_ms": N}`. Any other caller
gets 403. Errors: 400 `M_URL_NOT_SET`, 502 `M_CONNECTION_FAILED`, 504
`M_CONNECTION_TIMEOUT` (30 seconds), and 502 `M_BAD_STATUS` with `status` and
`body`.

**Timestamps.** On a service's `PUT /rooms/{roomId}/send/…` and `…/state/…`,
`?ts=<milliseconds>` becomes the event's `origin_server_ts`; a value that is not
an integer from 0 to 2^53-1 is 400 `M_INVALID_PARAM`. Other callers' `ts` is
ignored.

**Rate limits.** A service registered `rate_limited: false` skips the per-user
`matrix_*` buckets when it authenticates with its `as_token`. The registration
and login buckets count per client address and still apply. With `true`, or
without the key, it is limited like a user.

**Room directory.** `PUT
/directory/list/appservice/{networkId}/{roomId}` with `{"visibility":
"public"|"private"}` (services only) lists or unlists a room under the service's
network (`matrix_appservice_room_list`). `/publicRooms` shows these rooms for
`third_party_instance_id` `<appserviceId>|<networkId>`, or together with the
main list for `include_all_networks: true`; giving both is 400.
