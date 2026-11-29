-- Store each account's interface locale (WBE-1049).
--
-- `locale` is the code of the language the instance words email and push text
-- to this account in: set from the registration request, `en` otherwise. It
-- is not `language`, the default posting language. No CHECK constraint: the
-- supported list lives in code (`crate::i18n::Locale`) and will grow.
ALTER TABLE users ADD COLUMN locale text NOT NULL DEFAULT 'en';
