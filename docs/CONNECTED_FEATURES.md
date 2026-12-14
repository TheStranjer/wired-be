# Connected feature vector

The ranking's signals for a post, frozen when the post was ranked, in a fixed
order. Small models learn from them whether the reader engaged. The server's
trainer and the Android app's on-device model both rely on the order and the
formulas below, so they are a contract.

**Schema version: 1** (`SCHEMA_VERSION` in
`src/services/connected/features.rs`).

| i | name | value |
|---|---|---|
| 0 | `affinity` | `clamp(author_affinity / 10, -1, 1)` |
| 1 | `social_proof` | `clamp(social_proof / 5, -1, 1)` |
| 2 | `velocity` | the ranking's velocity signal, 0..1 |
| 3 | `tag_affinity` | `clamp(tag_affinity / 10, -1, 1)` |
| 4 | `text_similarity` | per-ranking z-score of the cosine / 2, clamped -1..1; 0 when unknown |
| 5 | `image_similarity` | same, for image vectors |
| 6 | `followed` | 1 if the viewer follows the author, else 0 |
| 7 | `two_hop` | 1 if reach is two-hop, else 0 |
| 8 | `new_author` | 1 if the author is new, else 0 |
| 9 | `age` | `min(age_hours / 48, 1)` |

The z-score is taken over the posts of one ranking that have a similarity. It is
0 for all of them when fewer than two have one or they are all but equal. The
score itself only counts the part above 0.

## Who uses it

The vectors are for two of the Connected consents:

- `learning`: the models are trained on the server.
- `device`: the model runs on the phone, which receives the same vectors.

## Candidates for the device

`GET /api/v1/wired/timelines/connected/candidates?limit=500` (scope
`read:statuses`) serves `device` readers the batch their phone reranks; anyone
else gets a 403. `limit` is 1 to 1000, 500 by default, and outside that is a
422.

```json
{"schema": 1,
 "feature_names": ["affinity", "social_proof", "velocity", "tag_affinity",
                   "text_similarity", "image_similarity", "followed", "two_hop",
                   "new_author", "age"],
 "candidates": [{"id": "…",
                 "features": [0.1, 0, 0.4, 0, 0.3, 0, 1, 0, 0, 0.2],
                 "server_score": 0.83, "exploration": false,
                 "reasons": [{"kind": "followed"}]}]}
```

The order is the server's ranking by the hand weights and the reader's sliders,
never a learned model. `server_score` includes the fade with age described under
"Ranking with the model". Apps fetch the posts with `GET /api/v1/statuses?id[]=…`
(40 per call). Nothing is stored or logged, and while the Connected mode is off
`candidates` is empty.

## Where it is kept

`connected_snapshots.details` holds one `{"f": [...], "x": bool, "s": number}`
per post of a snapshot, parallel to `status_ids`: `f` is the vector, `x`
whether the post filled an exploration slot and `s` its hand-weighted score
before author diversity, whichever score ordered it. It is NULL in snapshots written before the column existed, which
read back as zeros.

`connected_served` holds the training examples of `learning` readers only: one
row per reader and post, written the first time the timeline served it, with the
vector, `schema_version`, score and exploration flag. A row is kept 30 days, and
goes when its reader leaves the learning tier or deletes the account, when its
post is deleted, or when the Connected mode is turned off.

The same rows keep a refresh fresh. For 24 hours after a row is written, a post
its reader dwelt on for 4 seconds or opened anything of is left out of their
ranking, and any other is ranked at 0.3 of its score. The vector is unchanged.

Apps add what the reader did with
`POST /api/v1/wired/timelines/connected/impressions` (scope `write:accounts`,
`learning` readers only, anyone else gets a 403):

```json
{"impressions": [{"status_id": "…", "dwell_ms": 5400, "opened_thread": true,
  "opened_media": false, "opened_profile": false, "opened_link": false}]}
```

A report holds 1 to 200 items. `dwell_ms` is 0 to 3600000 and the `opened_*`
keys default to `false`. The answer `{"accepted": n}` counts the items that
matched a row served to the reader in the last 48 hours; other ids are ignored.
Dwell time adds up across reports, to at most one hour per row, and an opened
flag stays set. While the Connected mode is off, nothing is accepted.

## Training

Once a day, unless the Connected mode is off, the server trains on the served
rows that are 1 to 30 days old and stores the attempt in `connected_models` (the
newest 30 are kept). A model is activated only with at least 2000 examples, at
least 50 engaged ones, and an AUC on the newest fifth that exceeds the hand
weights' by more than 0.01. The admin config subkey `learned_ranking` does not
affect training.

## Ranking with the model

The activated model orders the timeline of a `learning` reader while the
`learned_ranking` subkey is on; everyone else gets the hand-weighted score. The
reader's sliders scale features 0 to 5 (`affinity`, `social_proof`, `velocity`,
`tag_affinity`, `content`, `visual`) before the heads see them, and `replies`
weights the reply head. The combined score is raised by 3 so that it is never
negative, then takes the same out-of-network discount and new-author boost as
the hand score. Stored vectors are unscaled.

Either score, after the discount of a served post, halves with every 12 hours of
the post's age (a negative one is left as it is). The vector is unchanged.

## Discovery

A follow made through `POST /api/v1/accounts/{id}/follow` or
`POST /api/v1/follows` is recorded in `connected_discoveries` when a Connected
ranking of the follower from the last two hours held a post by the followed
account. Repeat follows of an account already followed or requested are not
recorded. A row is kept 30 days and goes when either account is deleted. The
admin status answers the count as `discovery.follows_from_connected_30d`.

## Versioning

A change of order, formula or count bumps `SCHEMA_VERSION`. Models trained on
another version are not used.
