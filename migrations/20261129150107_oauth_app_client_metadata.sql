-- RFC 7591 client metadata (POST /oauth/register, the Matrix OAuth 2.0 API):
-- the homepage, logo and legal links a consent page shows beside the name.
-- All optional: apps registered through POST /api/v1/apps carry none.
ALTER TABLE oauth_apps
    ADD COLUMN client_uri text,
    ADD COLUMN logo_uri text,
    ADD COLUMN tos_uri text,
    ADD COLUMN policy_uri text;
