//! The instance's email templates: plain-text messages worded in the
//! recipient's locale, one function per letter.
//!
//! The reference is Pleroma's `lib/pleroma/emails/user_email.ex` and
//! `lib/pleroma/emails/admin_email.ex`, whose HTML bodies are kept here as
//! text: every message this module returns is an [`Email`] with a `text_body`
//! only. The wording lives in the message catalog (`mail.<letter>.subject`
//! and `mail.<letter>.body` in `src/i18n/locales/en.json`); each function
//! takes the recipient's [`Locale`], words the letter with
//! [`t`] (English when the locale's message is missing or
//! stale) and marks the [`Email`] with that locale, which the SMTP transport
//! sends as `Content-Language`. The instance name comes from `INSTANCE_NAME`
//! ([`Config::instance_name`], the `{instance}` placeholder) and a link given
//! as a path is completed against `BASE_URL` ([`Config::base_url`]), so a
//! body always carries the absolute URL the recipient can open. Later
//! tickets queue these through [`deliver_later`](super::deliver_later);
//! nothing in this module touches the database or the relay.

use crate::{
    config::Config,
    i18n::{Locale, t},
    mailer::Email,
};

/// The three facts a report letter states about the report.
#[derive(Clone, Copy, Debug)]
pub struct ReportFacts<'a> {
    /// The nickname of the account that filed the report.
    pub reporter: &'a str,
    /// The nickname of the account the report is about.
    pub account: &'a str,
    /// The reporter's comment, quoted as written.
    pub comment: &'a str,
}

/// The registration confirmation letter: `to` must prove the address by
/// opening `link` (Pleroma's `account_confirmation_email`).
#[must_use]
pub fn registration_confirmation(config: &Config, locale: Locale, to: &str, link: &str) -> Email {
    let link = absolute_link(config, link);
    let args = [
        ("instance", config.instance_name.as_str()),
        ("link", link.as_str()),
    ];
    letter(locale, to, "registration_confirmation", &args)
}

/// The password reset letter carrying `link` (Pleroma's
/// `password_reset_email`): only the holder of the mailbox can use it, and a
/// reset is never performed by the email itself.
#[must_use]
pub fn password_reset(config: &Config, locale: Locale, to: &str, link: &str) -> Email {
    let link = absolute_link(config, link);
    let args = [
        ("instance", config.instance_name.as_str()),
        ("link", link.as_str()),
    ];
    letter(locale, to, "password_reset", &args)
}

/// The approval letter: staff let `to` onto the instance (Pleroma's
/// successful-registration notice), so the account is live.
#[must_use]
pub fn account_approved(config: &Config, locale: Locale, to: &str) -> Email {
    let args = [("instance", config.instance_name.as_str())];
    letter(locale, to, "account_approved", &args)
}

/// The rejection letter: staff refused `to`'s registration on the instance.
#[must_use]
pub fn account_rejected(config: &Config, locale: Locale, to: &str) -> Email {
    let args = [("instance", config.instance_name.as_str())];
    letter(locale, to, "account_rejected", &args)
}

/// The user invitation letter: `to` may register on the instance through
/// `link` (Pleroma's `user_invitation_email`).
#[must_use]
pub fn user_invitation(config: &Config, locale: Locale, to: &str, link: &str) -> Email {
    let link = absolute_link(config, link);
    let args = [
        ("instance", config.instance_name.as_str()),
        ("link", link.as_str()),
    ];
    letter(locale, to, "user_invitation", &args)
}

/// The report letter to an admin mailbox `to`: the reporter filed a report
/// about the account, quoting their comment (Pleroma's `AdminEmail.report`,
/// as text).
#[must_use]
pub fn report_to_admin(
    config: &Config,
    locale: Locale,
    to: &str,
    facts: &ReportFacts<'_>,
) -> Email {
    let args = [
        ("instance", config.instance_name.as_str()),
        ("reporter", facts.reporter),
        ("account", facts.account),
        ("comment", facts.comment),
    ];
    letter(locale, to, "report_to_admin", &args)
}

/// The letter `mail.<name>` worded in `locale` with `args`, addressed to
/// `to` and marked as written in `locale`.
fn letter(locale: Locale, to: &str, name: &str, args: &[(&str, &str)]) -> Email {
    let subject = t(locale, &format!("mail.{name}.subject"), args);
    let body = t(locale, &format!("mail.{name}.body"), args);
    Email::new(to, &subject, &body).with_locale(locale)
}

/// The absolute URL for `link`: kept verbatim when it already carries a
/// scheme, hung off [`Config::base_url`] when it is a path (extra slashes
/// at the join collapse into one).
fn absolute_link(config: &Config, link: &str) -> String {
    if link.starts_with("http://") || link.starts_with("https://") {
        return link.to_owned();
    }
    format!("{}/{}", config.base_url, link.trim_matches('/'))
}

#[cfg(test)]
mod tests;
