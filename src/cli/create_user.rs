//! The `create-user` command: an ordinary local account whose password
//! comes from standard input or is generated.

use crate::{error::AppResult, models::user::User, state::AppState, util::token::random_token};

use super::{
    Command,
    account::create_local_account,
    flags::{flag_value, set_flag, split_flag},
    read_password_from_stdin,
};

/// The fewest characters a generated password has, whatever the minimum.
const MIN_GENERATED_LEN: usize = 24;

/// The `create-user` help text, printed by `wired-be create-user --help`.
pub const CREATE_USER_USAGE: &str = "\
wired-be create-user — create an ordinary local account

USAGE:
    wired-be create-user --nickname NICK --email EMAIL [--password-stdin]

OPTIONS:
        --nickname NICK     Nickname of the new account (required)
        --email EMAIL       Email address of the new account (required)
        --password-stdin    Read the password from standard input; without
                            it a random password is generated and printed
                            to standard output, once
    -h, --help              Print this help

The account goes through the same registration path as
`POST /api/v1/accounts` (nickname, email and password rules apply). It
starts email-confirmed and approved, and it has no staff role.
";

/// Where the new account's password comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordSource {
    /// `--password-stdin`: the first line of standard input.
    Stdin,
    /// No flag: a random password, printed once to standard output.
    Generated,
}

/// The flags of `create-user`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateUserArgs {
    /// `--nickname`: the handle of the new account.
    pub nickname: String,
    /// `--email`: the address of the new account.
    pub email: String,
    /// `--password-stdin` given or not.
    pub password: PasswordSource,
}

/// The `create-user` argument list: the two value flags, each at most
/// once, and the optional `--password-stdin` switch.
pub(super) fn parse_create_user(args: &[String]) -> Result<Command, String> {
    let mut nickname: Option<String> = None;
    let mut email: Option<String> = None;
    let mut password = PasswordSource::Generated;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, attached) = split_flag(arg);
        match flag {
            "--nickname" => set_flag(
                &mut nickname,
                flag_value(attached, &mut iter, flag, CREATE_USER_USAGE)?,
                flag,
                CREATE_USER_USAGE,
            )?,
            "--email" => set_flag(
                &mut email,
                flag_value(attached, &mut iter, flag, CREATE_USER_USAGE)?,
                flag,
                CREATE_USER_USAGE,
            )?,
            "--password-stdin" => {
                if attached.is_some() {
                    return Err(format!(
                        "`--password-stdin` takes no value\n\n{CREATE_USER_USAGE}"
                    ));
                }
                password = PasswordSource::Stdin;
            }
            "-h" | "--help" => return Ok(Command::Help(CREATE_USER_USAGE)),
            other => {
                return Err(format!(
                    "unknown flag `{other}` for create-user\n\n{CREATE_USER_USAGE}"
                ));
            }
        }
    }
    let nickname = nickname
        .ok_or_else(|| format!("create-user requires --nickname\n\n{CREATE_USER_USAGE}"))?;
    let email =
        email.ok_or_else(|| format!("create-user requires --email\n\n{CREATE_USER_USAGE}"))?;
    Ok(Command::CreateUser(CreateUserArgs {
        nickname,
        email,
        password,
    }))
}

/// A random password at least `min_len` characters long.
///
/// It is never shorter than 24 characters. The characters are the
/// base64url alphabet `A-Za-z0-9-_`, drawn from the OS CSPRNG.
#[must_use]
pub fn generated_password(min_len: usize) -> String {
    let chars = min_len.max(MIN_GENERATED_LEN);
    let bytes = chars.div_ceil(4).saturating_mul(3);
    random_token(bytes)
}

/// The password for `source`: standard input, or a generated one that
/// satisfies the instance's minimum length.
///
/// # Errors
///
/// Any [`std::io::Error`] from reading standard input.
pub fn resolve_password(state: &AppState, source: PasswordSource) -> std::io::Result<String> {
    match source {
        PasswordSource::Stdin => read_password_from_stdin(),
        PasswordSource::Generated => Ok(generated_password(state.config.min_password_length)),
    }
}

/// Creates the ordinary local account `create-user` promises.
///
/// The account is confirmed and approved whatever the registration modes
/// say, and has no staff role. The caller resolves `password`; this
/// function never reads standard input.
///
/// # Errors
///
/// The registration refusal (the 422-shaped field map a
/// [`RegisterError`](crate::models::user::register::RegisterError::Invalid)
/// becomes) or a hashing, key-generation or database failure, each as an
/// [`AppError`](crate::error::AppError).
pub async fn create_user(
    state: &AppState,
    args: &CreateUserArgs,
    password: &str,
) -> AppResult<User> {
    create_local_account(state, &args.nickname, &args.email, password).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{USAGE, parse_args};

    /// One `&str` slice as the owned argument list the parser reads.
    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// The args `create-user --nickname bob --email bob@example.org` spells.
    fn bob(password: PasswordSource) -> Command {
        Command::CreateUser(CreateUserArgs {
            nickname: "bob".to_owned(),
            email: "bob@example.org".to_owned(),
            password,
        })
    }

    /// With `--password-stdin` the source is stdin.
    #[test]
    fn create_user_with_the_switch_reads_stdin() {
        let parsed = parse_args(&argv(&[
            "create-user",
            "--nickname",
            "bob",
            "--email",
            "bob@example.org",
            "--password-stdin",
        ]));
        assert_eq!(parsed, Ok(bob(PasswordSource::Stdin)));
    }

    /// Without the switch the password is generated.
    #[test]
    fn create_user_without_the_switch_generates() {
        let parsed = parse_args(&argv(&[
            "create-user",
            "--nickname",
            "bob",
            "--email",
            "bob@example.org",
        ]));
        assert_eq!(parsed, Ok(bob(PasswordSource::Generated)));
    }

    /// Repeating the switch is harmless.
    #[test]
    fn create_user_accepts_a_repeated_switch() {
        let parsed = parse_args(&argv(&[
            "create-user",
            "--password-stdin",
            "--nickname=bob",
            "--password-stdin",
            "--email=bob@example.org",
        ]));
        assert_eq!(parsed, Ok(bob(PasswordSource::Stdin)));
    }

    /// The `=`-attached values parse in any order.
    #[test]
    fn create_user_accepts_attached_values() {
        let parsed = parse_args(&argv(&[
            "create-user",
            "--email=bob@example.org",
            "--nickname=bob",
        ]));
        assert_eq!(parsed, Ok(bob(PasswordSource::Generated)));
    }

    /// A missing required flag is named and the error carries the usage.
    #[test]
    fn create_user_requires_nickname_and_email() {
        let missing_nickname = parse_args(&argv(&["create-user", "--email", "b"])).unwrap_err();
        assert!(
            missing_nickname.contains("--nickname"),
            "the error names the flag: {missing_nickname}"
        );
        assert!(
            missing_nickname.contains(CREATE_USER_USAGE),
            "the error carries the usage: {missing_nickname}"
        );
        let missing_email = parse_args(&argv(&["create-user", "--nickname", "a"])).unwrap_err();
        assert!(
            missing_email.contains("--email"),
            "the error names the flag: {missing_email}"
        );
        assert!(
            missing_email.contains(CREATE_USER_USAGE),
            "the error carries the usage: {missing_email}"
        );
    }

    /// Repeated, blank, valueless, valued-switch and unknown flags are refused
    /// with the `create-user` usage.
    #[test]
    fn create_user_refuses_broken_argument_lists() {
        for args in [
            vec!["create-user", "--nickname", "a", "--nickname", "b"],
            vec!["create-user", "--nickname", "  ", "--email", "b"],
            vec!["create-user", "--nickname", "a", "--email"],
            vec![
                "create-user",
                "--password-stdin=yes",
                "--nickname",
                "a",
                "--email",
                "b",
            ],
            vec!["create-user", "--admin", "--nickname", "a", "--email", "b"],
        ] {
            let Err(err) = parse_args(&argv(&args)) else {
                panic!("`{args:?}` must be refused");
            };
            assert!(
                err.contains(CREATE_USER_USAGE),
                "`{args:?}` carries the usage: {err}"
            );
        }
    }

    /// `create-user --help` prints its own usage, and the top-level usage
    /// lists the command.
    #[test]
    fn create_user_help_and_top_level_listing() {
        assert_eq!(
            parse_args(&argv(&["create-user", "--help"])),
            Ok(Command::Help(CREATE_USER_USAGE))
        );
        assert!(USAGE.contains("create-user"), "the top-level help lists it");
    }

    /// A generated password is long enough for the minimum asked.
    #[test]
    fn generated_password_meets_the_minimum() {
        assert!(generated_password(0).len() >= 24, "0 gives at least 24");
        assert!(generated_password(8).len() >= 24, "8 gives at least 24");
        assert!(generated_password(40).len() >= 40, "40 gives at least 40");
    }

    /// A generated password uses only the base64url alphabet.
    #[test]
    fn generated_password_uses_the_url_safe_alphabet() {
        let password = generated_password(64);
        assert!(
            password
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "unexpected character in {password}"
        );
    }

    /// Two generated passwords differ.
    #[test]
    fn generated_passwords_differ() {
        assert_ne!(
            generated_password(8),
            generated_password(8),
            "each call draws fresh randomness"
        );
    }
}
