//! Tests of the letter templates: the English wording, the German test
//! catalog, the stale-translation fallback and verbatim substitution.

use super::*;
use crate::{config::Config, i18n::install_test_catalog};

/// The fixed test-instance configuration the templates render against.
fn config() -> Config {
    Config::for_tests()
}

/// The instance name and base URL of [`config`], the two facts every
/// template must echo.
const NAME: &str = "Wired";
/// The base URL of [`config`].
const BASE: &str = "https://test.example";

/// The shipped English catalog, the fallback of every test catalog below.
const ENGLISH: &str = include_str!("../../i18n/locales/en.json");

/// German `mail.*` messages for every letter.
const GERMAN: &str = r#"{"mail":{
  "account_approved":{"subject":"Dein Konto bei {instance} ist freigegeben","body":"Dein Konto bei {instance} wurde freigegeben.\n"},
  "account_rejected":{"subject":"Dein Konto bei {instance} wurde abgelehnt","body":"Deine Registrierung bei {instance} wurde abgelehnt.\n"},
  "password_reset":{"subject":"Passwort zuruecksetzen","body":"Passwortwechsel fuer {instance}:\n{link}\n"},
  "registration_confirmation":{"subject":"{instance} Kontobestaetigung","body":"Danke fuer die Registrierung bei {instance}.\n{link}\n"},
  "report_to_admin":{"subject":"{instance} Meldung","body":"Meldung auf {instance} von @{reporter}, Konto @{account}: {comment}\n"},
  "user_invitation":{"subject":"Einladung zu {instance}","body":"Du bist zu {instance} eingeladen.\n{link}\n"}
}}"#;

/// The report facts the report tests use.
fn facts(comment: &str) -> ReportFacts<'_> {
    ReportFacts {
        reporter: "alice",
        account: "bob",
        comment,
    }
}

#[test]
fn registration_confirmation_carries_the_link_and_the_instance_name() {
    let email =
        registration_confirmation(&config(), Locale::En, "new@example.org", "/confirm/tok1");
    assert_eq!(email.to(), "new@example.org", "recipient");
    assert!(
        email.subject().contains(NAME),
        "subject names the instance: {}",
        email.subject()
    );
    assert!(
        email.text_body().contains(NAME),
        "body names the instance: {}",
        email.text_body()
    );
    assert!(
        email.text_body().contains(&format!("{BASE}/confirm/tok1")),
        "body carries the BASE_URL-built link: {}",
        email.text_body()
    );
    assert_eq!(email.html_body(), None, "plain text only");
}

#[test]
fn password_reset_carries_the_link_and_the_instance_name() {
    let email = password_reset(&config(), Locale::En, "who@example.org", "/reset/token2");
    assert_eq!(email.to(), "who@example.org", "recipient");
    assert_eq!(email.subject(), "Password reset", "Pleroma's subject");
    assert!(
        email.text_body().contains(NAME)
            && email.text_body().contains(&format!("{BASE}/reset/token2")),
        "body names the instance and carries the link: {}",
        email.text_body()
    );
}

#[test]
fn password_reset_carries_the_frontend_link() {
    let mut config = config();
    config.frontend_base_url = "https://fe.example".to_owned();
    let link = crate::api::password_reset::frontend_link(&config, "token3");
    let email = password_reset(&config, Locale::En, "who@example.org", &link);
    assert!(
        email
            .text_body()
            .contains("https://fe.example/password_reset/token3"),
        "body carries the frontend reset link: {}",
        email.text_body()
    );
}

#[test]
fn account_approved_names_the_instance() {
    let email = account_approved(&config(), Locale::En, "waiting@example.org");
    assert_eq!(email.to(), "waiting@example.org", "recipient");
    assert!(
        email.subject().contains(NAME) && email.text_body().contains(NAME),
        "both name the instance: {} / {}",
        email.subject(),
        email.text_body()
    );
}

#[test]
fn account_rejected_names_the_instance() {
    let email = account_rejected(&config(), Locale::En, "doomed@example.org");
    assert_eq!(email.to(), "doomed@example.org", "recipient");
    assert!(
        email.subject().contains(NAME) && email.text_body().contains(NAME),
        "both name the instance: {} / {}",
        email.subject(),
        email.text_body()
    );
}

#[test]
fn user_invitation_carries_the_link_and_the_instance_name() {
    let email = user_invitation(
        &config(),
        Locale::En,
        "friend@example.org",
        "/main/auth/register?token=inv1",
    );
    assert_eq!(email.to(), "friend@example.org", "recipient");
    assert!(
        email.subject().contains(NAME),
        "subject names the instance: {}",
        email.subject()
    );
    assert!(
        email
            .text_body()
            .contains(&format!("{BASE}/main/auth/register?token=inv1")),
        "body carries the BASE_URL-built link: {}",
        email.text_body()
    );
}

#[test]
fn report_to_admin_names_everyone_involved() {
    let email = report_to_admin(
        &config(),
        Locale::En,
        "admin@example.org",
        &facts("posted spam"),
    );
    assert_eq!(email.to(), "admin@example.org", "the admin receives it");
    assert!(
        email.subject().contains(NAME),
        "subject names the instance: {}",
        email.subject()
    );
    let body = email.text_body();
    assert!(
        body.contains("@alice") && body.contains("@bob") && body.contains("posted spam"),
        "body states reporter, account and comment: {body}"
    );
}

#[test]
fn absolute_links_are_kept_verbatim() {
    let email = password_reset(
        &config(),
        Locale::En,
        "who@example.org",
        "https://other.example/r/1",
    );
    assert!(
        email.text_body().contains("https://other.example/r/1"),
        "a full URL is not rewritten onto BASE_URL: {}",
        email.text_body()
    );
}

#[test]
fn link_paths_join_the_base_url_with_one_slash() {
    for path in ["confirm/abc", "/confirm/abc", "//confirm/abc//"] {
        let email = registration_confirmation(&config(), Locale::En, "n@e.org", path);
        assert!(
            email.text_body().contains(&format!("{BASE}/confirm/abc")),
            "path {path:?} joins onto one slash: {}",
            email.text_body()
        );
    }
}

#[test]
fn english_letters_keep_their_exact_wording() {
    let config = config();
    let cases = [
        (
            registration_confirmation(&config, Locale::En, "a@b.example", "/c/1"),
            "Wired account confirmation",
            "Thank you for registering on Wired.\n\nEmail confirmation is required to activate the account.\nPlease open the following link to activate your account:\n\nhttps://test.example/c/1\n",
        ),
        (
            password_reset(&config, Locale::En, "a@b.example", "/r/1"),
            "Password reset",
            "Someone has requested a password change for your account at Wired.\n\nIf it was you, open the following link to proceed:\n\nhttps://test.example/r/1\n\nIf it was someone else, nothing to worry about: your data is\nsecure and your password has not been changed.\n",
        ),
        (
            account_approved(&config, Locale::En, "a@b.example"),
            "Your account on Wired is approved",
            "Your account at Wired has been approved by the instance staff.\n\nYou can sign in and start posting now.\n",
        ),
        (
            account_rejected(&config, Locale::En, "a@b.example"),
            "Your account on Wired has been rejected",
            "Your registration at Wired has been reviewed and rejected by\nthe instance staff.\n\nIf you believe this is a mistake, contact the instance\nadministrators and explain.\n",
        ),
        (
            user_invitation(&config, Locale::En, "a@b.example", "/i/1"),
            "Invitation to Wired",
            "You are invited to Wired.\n\nOpen the following link to register:\n\nhttps://test.example/i/1\n",
        ),
        (
            report_to_admin(&config, Locale::En, "a@b.example", &facts("posted spam")),
            "Wired Report",
            "A report was filed on Wired.\n\nReported by: @alice\nReported account: @bob\nComment: posted spam\n",
        ),
    ];
    for (email, subject, body) in cases {
        assert_eq!(email.subject(), subject, "subject");
        assert_eq!(email.text_body(), body, "body of {subject}");
        assert_eq!(email.locale(), Locale::En, "marked English");
    }
}

#[test]
fn every_letter_is_worded_in_german_for_a_german_recipient() {
    let _catalog = install_test_catalog(&[(Locale::En, ENGLISH), (Locale::De, GERMAN)]);
    let config = config();
    let cases = [
        (
            registration_confirmation(&config, Locale::De, "a@b.example", "/c/1"),
            "Wired Kontobestaetigung",
            "Danke fuer die Registrierung bei Wired.\nhttps://test.example/c/1\n",
        ),
        (
            password_reset(&config, Locale::De, "a@b.example", "/r/1"),
            "Passwort zuruecksetzen",
            "Passwortwechsel fuer Wired:\nhttps://test.example/r/1\n",
        ),
        (
            account_approved(&config, Locale::De, "a@b.example"),
            "Dein Konto bei Wired ist freigegeben",
            "Dein Konto bei Wired wurde freigegeben.\n",
        ),
        (
            account_rejected(&config, Locale::De, "a@b.example"),
            "Dein Konto bei Wired wurde abgelehnt",
            "Deine Registrierung bei Wired wurde abgelehnt.\n",
        ),
        (
            user_invitation(&config, Locale::De, "a@b.example", "/i/1"),
            "Einladung zu Wired",
            "Du bist zu Wired eingeladen.\nhttps://test.example/i/1\n",
        ),
        (
            report_to_admin(&config, Locale::De, "a@b.example", &facts("Spam")),
            "Wired Meldung",
            "Meldung auf Wired von @alice, Konto @bob: Spam\n",
        ),
    ];
    for (email, subject, body) in cases {
        assert_eq!(email.subject(), subject, "German subject");
        assert_eq!(email.text_body(), body, "German body of {subject}");
        assert_eq!(email.locale(), Locale::De, "marked German");
    }
}

#[test]
fn a_locale_without_messages_gets_english() {
    let _catalog = install_test_catalog(&[(Locale::En, ENGLISH), (Locale::De, GERMAN)]);
    let email = account_approved(&config(), Locale::Ja, "a@b.example");
    assert_eq!(
        email.subject(),
        "Your account on Wired is approved",
        "English wording"
    );
    assert_eq!(
        email.locale(),
        Locale::Ja,
        "still marked with the recipient's locale"
    );
}

#[test]
fn a_stale_german_message_falls_back_to_english() {
    let stale = r#"{"mail":{"account_approved":{
        "subject":"Dein Konto bei {instanz} ist freigegeben",
        "body":"Dein Konto bei {instance} wurde freigegeben.\n"}}}"#;
    let _catalog = install_test_catalog(&[(Locale::En, ENGLISH), (Locale::De, stale)]);
    let email = account_approved(&config(), Locale::De, "a@b.example");
    assert_eq!(
        email.subject(),
        "Your account on Wired is approved",
        "the subject's placeholders differ from English's, so English is used"
    );
    assert_eq!(
        email.text_body(),
        "Dein Konto bei Wired wurde freigegeben.\n",
        "the intact body stays German"
    );
}

#[test]
fn a_report_comment_with_a_placeholder_comes_out_verbatim() {
    for locale in [Locale::En, Locale::De] {
        let _catalog = install_test_catalog(&[(Locale::En, ENGLISH), (Locale::De, GERMAN)]);
        let email = report_to_admin(
            &config(),
            locale,
            "a@b.example",
            &facts("see {instance} and {link}"),
        );
        assert!(
            email.text_body().contains("see {instance} and {link}"),
            "the comment is not substituted again: {}",
            email.text_body()
        );
    }
}
