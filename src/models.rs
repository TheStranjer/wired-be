//! Domain types and database access.
//!
//! Per `docs/ARCHITECTURE.md` decisions 2 and 3 each module owns one table
//! (or one closely-coupled group of them, like the OAuth token and
//! authorization-code tables, or the three that make up a chat): a
//! `FromRow` struct for the row plus the
//! runtime-checked queries that touch
//! it (`sqlx::query_as::<_, T>`; never the `query!` family). Two modules are
//! the exceptions: [`relationship`] owns no table; it is the batched loader
//! that reads `follows` to build the `Relationship` entity (and will read
//! each later flag table as its ticket lands); [`status_visibility`] owns
//! no table either — it is the single statement of the who-may-see-a-status
//! rules, reading `statuses` beside `follows`, `status_mentions` and
//! `blocks`. And one more follows the rule with a twist:
//! [`scheduled_status`] owns a single table but keeps its payload as opaque
//! `jsonb` — the create-status params as received — for a later slice to
//! replay. [`activity`] is a second table-less reader: one `UNION ALL`
//! across the tables that store a federating fact, answering the incoming
//! dispatcher's lookup of a stored remote activity by its `ap_id` text and
//! the `GET /activities/{uuid}` route's lookup of this instance's own
//! activity by the row's `UUIDv7`. Nothing here knows
//! about HTTP, though every fallible function returns
//! [`AppError`](crate::error::AppError), the crate's single error type, so
//! handlers can use `?`.

pub mod account_note;
pub mod activity;
pub mod activitypub_actor;
pub mod announcement;
pub mod backup;
pub mod block;
pub mod bookmark;
pub mod bookmark_folder;
pub mod chat;
pub mod conversation;
pub mod conversation_mute;
pub mod custom_emoji;
pub mod domain_block;
pub mod emoji_reaction;
pub mod endorsement;
pub mod favourite;
pub mod featured_live;
pub mod featured_tag;
pub mod filter;
pub mod follow;
pub mod hashtag;
pub mod hashtag_follow;
pub mod idempotency_key;
pub mod instance;
pub mod instance_policy_domain;
pub mod instance_rule;
pub mod instance_secret;
pub mod instance_setting;
pub mod invite_token;
pub mod job;
pub mod link_card;
pub mod list;
pub mod marker;
pub mod matrix_account;
#[cfg(feature = "matrix")]
pub mod matrix_appservice_e2ee;
pub mod matrix_appservice_outbox;
#[cfg(feature = "matrix")]
pub mod matrix_backup_key;
#[cfg(feature = "matrix")]
pub mod matrix_backup_version;
#[cfg(feature = "matrix")]
pub mod matrix_destination;
#[cfg(feature = "matrix")]
pub mod matrix_destination_room;
pub mod matrix_device;
#[cfg(feature = "matrix")]
pub mod matrix_event;
#[cfg(feature = "matrix")]
pub mod matrix_event_relation;
#[cfg(feature = "matrix")]
pub mod matrix_event_search;
#[cfg(feature = "matrix")]
pub mod matrix_event_stream;
#[cfg(feature = "matrix")]
pub mod matrix_event_txn;
#[cfg(feature = "matrix")]
pub mod matrix_federation_job;
#[cfg(feature = "matrix")]
pub mod matrix_federation_outbox;
#[cfg(feature = "matrix")]
pub mod matrix_filter;
#[cfg(feature = "matrix")]
pub mod matrix_invite_room_state;
#[cfg(feature = "matrix")]
pub mod matrix_knock_room_state;
#[cfg(feature = "matrix")]
pub mod matrix_lazy_members_sent;
#[cfg(feature = "matrix")]
pub mod matrix_media;
#[cfg(feature = "matrix")]
pub mod matrix_media_pending;
#[cfg(feature = "matrix")]
pub mod matrix_media_thumbnail;
#[cfg(feature = "matrix")]
pub mod matrix_membership_sync;
#[cfg(feature = "matrix")]
pub mod matrix_partial_state;
#[cfg(feature = "matrix")]
pub mod matrix_presence;
#[cfg(feature = "matrix")]
pub mod matrix_presence_outbound;
pub mod matrix_profile;
#[cfg(feature = "matrix")]
pub mod matrix_public_room;
#[cfg(feature = "matrix")]
pub mod matrix_push_action;
pub mod matrix_push_rule;
#[cfg(feature = "matrix")]
pub mod matrix_pusher;
#[cfg(feature = "matrix")]
pub mod matrix_receipt;
#[cfg(feature = "matrix")]
pub mod matrix_redaction;
#[cfg(feature = "matrix")]
pub mod matrix_remote_device;
#[cfg(feature = "matrix")]
pub mod matrix_remote_media;
#[cfg(feature = "matrix")]
pub mod matrix_remote_profile;
pub mod matrix_report;
#[cfg(feature = "matrix")]
pub mod matrix_room;
#[cfg(feature = "matrix")]
pub mod matrix_room_access;
#[cfg(feature = "matrix")]
pub mod matrix_room_alias;
#[cfg(feature = "matrix")]
pub mod matrix_room_state;
#[cfg(feature = "matrix")]
pub mod matrix_room_summary;
#[cfg(feature = "matrix")]
pub mod matrix_server_key;
#[cfg(feature = "matrix")]
pub mod matrix_server_notice_room;
#[cfg(feature = "matrix")]
pub mod matrix_state_group;
#[cfg(feature = "matrix")]
pub mod matrix_timeline;
#[cfg(feature = "matrix")]
pub mod matrix_typing;
#[cfg(feature = "matrix")]
pub mod matrix_url_preview;
#[cfg(feature = "matrix")]
pub mod matrix_user_directory;
pub mod media_attachment;
pub mod media_proxy_cache;
pub mod mention;
pub mod mfa_token;
pub mod moderation_log;
pub mod mute;
pub mod notification;
pub mod oauth_app;
pub mod oauth_login_state;
pub mod oauth_token;
pub mod password_reset;
pub mod pinned_status;
pub mod poll;
pub mod quote_authorization;
pub mod quote_request;
pub mod relationship;
pub mod relay;
pub mod report;
pub mod scheduled_status;
pub mod scrobble;
pub mod status;
pub mod status_edit;
pub mod status_search;
pub mod status_visibility;
pub mod suggestion;
pub mod user;
pub mod user_identity;
pub mod user_search;
pub mod web_push_subscription;
pub mod webhook;
