//! The `create-admin` command: its help text, flags, parser and the
//! account it creates.

use crate::{
    error::AppResult,
    models::user::{
        Flag, User,
        admin::{Role, set_role},
    },
    state::AppState,
};

use super::{
    Command,
    account::create_local_account,
    flags::{flag_value, set_flag, split_flag},
};

/// The `create-admin` help text, printed by `wired-be create-admin --help`.
pub const CREATE_ADMIN_USAGE: &str = "\
wired-be create-admin — create a local account with the admin role

USAGE:
    wired-be create-admin --nickname NICK --email EMAIL --password-stdin

OPTIONS:
        --nickname NICK     Nickname of the new account (required)
        --email EMAIL       Email address of the new account (required)
        --password-stdin    Read the account password from standard input
                            (required; the password never appears in the
                            process arguments)
    -h, --help              Print this help

The account is created through the same registration path as
`POST /api/v1/accounts` — the nickname and password rules apply — and
then granted `is_admin`. Since the address is typed by whoever holds
database access, the account starts email-confirmed and approved even
when `ACCOUNT_ACTIVATION_REQUIRED` or `REGISTRATIONS_APPROVAL_REQUIRED`
is on, so the first administrator of a closed instance can log in.
";

/// The flags of `create-admin`, parsed and checked for shape. The password
/// is deliberately not here: it arrives separately, from standard input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateAdminArgs {
    /// `--nickname`: the handle of the new account.
    pub nickname: String,
    /// `--email`: the address of the new account.
    pub email: String,
}

/// The `create-admin` argument list: the two value flags, each at most
/// once, and the required `--password-stdin` switch.
pub(super) fn parse_create_admin(args: &[String]) -> Result<Command, String> {
    let mut nickname: Option<String> = None;
    let mut email: Option<String> = None;
    let mut password_stdin = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (flag, attached) = split_flag(arg);
        match flag {
            "--nickname" => set_flag(
                &mut nickname,
                flag_value(attached, &mut iter, flag, CREATE_ADMIN_USAGE)?,
                flag,
                CREATE_ADMIN_USAGE,
            )?,
            "--email" => set_flag(
                &mut email,
                flag_value(attached, &mut iter, flag, CREATE_ADMIN_USAGE)?,
                flag,
                CREATE_ADMIN_USAGE,
            )?,
            "--password-stdin" => {
                if attached.is_some() {
                    return Err(format!(
                        "`--password-stdin` takes no value\n\n{CREATE_ADMIN_USAGE}"
                    ));
                }
                password_stdin = true;
            }
            "-h" | "--help" => return Ok(Command::Help(CREATE_ADMIN_USAGE)),
            other => {
                return Err(format!(
                    "unknown flag `{other}` for create-admin\n\n{CREATE_ADMIN_USAGE}"
                ));
            }
        }
    }
    if !password_stdin {
        return Err(format!(
            "create-admin requires --password-stdin: the password is read from standard input\
             \n\n{CREATE_ADMIN_USAGE}"
        ));
    }
    let nickname = nickname
        .ok_or_else(|| format!("create-admin requires --nickname\n\n{CREATE_ADMIN_USAGE}"))?;
    let email =
        email.ok_or_else(|| format!("create-admin requires --email\n\n{CREATE_ADMIN_USAGE}"))?;
    Ok(Command::CreateAdmin(CreateAdminArgs { nickname, email }))
}

/// Creates the administrator account `create-admin` promises.
///
/// The account goes through
/// [`create_local_user`](crate::models::user::register::create_local_user)
/// — every nickname, email and password rule of `POST /api/v1/accounts`
/// applies — with the two staff-creation bypasses the admin
/// `POST /api/v1/pleroma/admin/users` already runs (see
/// [`crate::api::admin::users`]): the address counts as proven, so
/// `ACCOUNT_ACTIVATION_REQUIRED` leaves the row confirmed and queues no
/// letter (the address was typed by whoever holds database access), and
/// the approval flag `REGISTRATIONS_APPROVAL_REQUIRED` stored is lifted, so
/// the first admin of a gated instance can log in and approve everybody
/// else. [`set_role`] then writes `is_admin = true`, and the returned row
/// carries it.
///
/// # Errors
///
/// The registration refusal (the 422-shaped field map a
/// [`RegisterError`](crate::models::user::register::RegisterError::Invalid)
/// becomes) or a hashing, key-generation or database failure, each as an
/// [`AppError`](crate::error::AppError).
pub async fn create_admin(
    state: &AppState,
    args: &CreateAdminArgs,
    password: &str,
) -> AppResult<User> {
    let stored = create_local_account(state, &args.nickname, &args.email, password).await?;
    set_role(&state.db, stored.id, Role::Admin, true).await?;
    Ok(User {
        is_admin: Flag::new(true),
        ..stored
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_args;

    /// One `&str` slice as the owned argument list the parser reads.
    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// The documented full command parses into its two flags, with the
    /// space-separated spelling.
    #[test]
    fn create_admin_parses_the_documented_shape() {
        let parsed = parse_args(&argv(&[
            "create-admin",
            "--nickname",
            "alice",
            "--email",
            "alice@example.org",
            "--password-stdin",
        ]));
        assert_eq!(
            parsed,
            Ok(Command::CreateAdmin(CreateAdminArgs {
                nickname: "alice".to_owned(),
                email: "alice@example.org".to_owned(),
            }))
        );
    }

    /// The `=`-attached flag values parse the same way, in any order.
    #[test]
    fn create_admin_accepts_attached_values() {
        let parsed = parse_args(&argv(&[
            "create-admin",
            "--password-stdin",
            "--email=a@b.example",
            "--nickname=a",
        ]));
        assert_eq!(
            parsed,
            Ok(Command::CreateAdmin(CreateAdminArgs {
                nickname: "a".to_owned(),
                email: "a@b.example".to_owned(),
            }))
        );
    }

    /// Every required part is demanded by name: the two value flags and
    /// the `--password-stdin` switch.
    #[test]
    fn create_admin_requires_every_flag() {
        let missing_password =
            parse_args(&argv(&["create-admin", "--nickname", "a", "--email", "b"])).unwrap_err();
        assert!(
            missing_password.contains("--password-stdin"),
            "the error names the missing switch: {missing_password}"
        );
        let missing_nickname =
            parse_args(&argv(&["create-admin", "--email", "b", "--password-stdin"])).unwrap_err();
        assert!(
            missing_nickname.contains("--nickname"),
            "the error names the missing flag: {missing_nickname}"
        );
        let missing_email = parse_args(&argv(&[
            "create-admin",
            "--nickname",
            "a",
            "--password-stdin",
        ]))
        .unwrap_err();
        assert!(
            missing_email.contains("--email"),
            "the error names the missing flag: {missing_email}"
        );
    }

    /// A flag without its value, a repeated flag, an empty value, an
    /// attached value on the switch and an unknown flag or command are
    /// all refused.
    #[test]
    fn create_admin_refuses_broken_argument_lists() {
        for args in [
            vec!["create-admin", "--nickname"],
            vec!["create-admin", "--email"],
            vec![
                "create-admin",
                "--nickname",
                "a",
                "--nickname",
                "b",
                "--password-stdin",
            ],
            vec![
                "create-admin",
                "--nickname",
                "  ",
                "--email",
                "b",
                "--password-stdin",
            ],
            vec![
                "create-admin",
                "--password-stdin=yes",
                "--nickname",
                "a",
                "--email",
                "b",
            ],
            vec![
                "create-admin",
                "--password",
                "--nickname",
                "a",
                "--email",
                "b",
            ],
            vec!["create", "--nickname", "a"],
        ] {
            assert!(
                parse_args(&argv(&args)).is_err(),
                "`{args:?}` must be refused"
            );
        }
    }

    /// The errors of `create-admin` carry its own usage text.
    #[test]
    fn create_admin_errors_carry_its_usage() {
        let err =
            parse_args(&argv(&["create-admin", "--email", "b", "--password-stdin"])).unwrap_err();
        assert!(
            err.contains(CREATE_ADMIN_USAGE),
            "the error carries the usage: {err}"
        );
    }
}
