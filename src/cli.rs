//! The `wired-be` command line: argument parsing and the account commands.
//!
//! With no arguments — or with the explicit `serve` command — the process
//! runs [`crate::serve`]: the HTTP server, the job worker and the periodic
//! scheduler. With `create-admin` it instead creates one local account
//! through the very [`create_local_user`](crate::models::user::register::create_local_user)
//! registration path `POST /api/v1/accounts` uses and grants it the admin
//! role, so an instance with closed registrations can still bootstrap its
//! first staff account:
//!
//! ```text
//! wired-be create-admin --nickname alice --email alice@example.org --password-stdin
//! ```
//!
//! The password arrives on standard input, never in the process arguments.
//!
//! `create-user` creates an ordinary (non-admin) account the same way. Its
//! password comes from standard input with `--password-stdin`; without the
//! flag a random one is generated and printed once to standard output.
//!
//! `reset-link` issues a password reset token for a local account and
//! prints the frontend reset link to standard output, sending no email.

mod account;
mod create_admin;
mod create_user;
mod flags;
mod reset_link;

pub use create_admin::{CREATE_ADMIN_USAGE, CreateAdminArgs, create_admin};
pub use create_user::{
    CREATE_USER_USAGE, CreateUserArgs, PasswordSource, create_user, generated_password,
    resolve_password,
};
pub use reset_link::{RESET_LINK_USAGE, ResetLinkArgs, reset_link};

/// The top-level help text, printed by `wired-be --help`.
pub const USAGE: &str = "\
wired-be — Wired's API-only fediverse backend

USAGE:
    wired-be [COMMAND]

COMMANDS:
    serve           Run the HTTP server, the job worker and the periodic
                    scheduler (the default with no command)
    create-admin    Create a local account and grant it the admin role
    create-user     Create an ordinary local account, with a password
                    from stdin or a generated one printed to stdout
    reset-link      Print a password reset link for a local account

OPTIONS:
    -h, --help      Print this help

Configuration comes from the environment (or a `.env` file):
`DATABASE_URL` and `BASE_URL` are required by every command that
touches the database. Run `wired-be <command> --help` for that
command's flags.
";

/// What the process was asked to do, one variant per command line shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Run [`crate::serve`]: the default with no arguments.
    Serve,
    /// Create an admin account from these flags and the stdin password.
    CreateAdmin(CreateAdminArgs),
    /// Create an ordinary account from these flags.
    CreateUser(CreateUserArgs),
    /// Print a password reset link for a local account.
    ResetLink(ResetLinkArgs),
    /// Print this text and exit successfully: `-h` or `--help`.
    Help(&'static str),
}

/// Parses the process arguments — `args` without the program name — into
/// the [`Command`] they spell. No arguments is [`Command::Serve`], the
/// shape the server operators type.
///
/// # Errors
///
/// A human-readable message for an unknown command or flag, a repeated or
/// valueless flag, or a missing required part of `create-admin` or
/// `create-user`, or a missing or surplus `reset-link` target.
pub fn parse_args(args: &[String]) -> Result<Command, String> {
    let Some((first, rest)) = args.split_first() else {
        return Ok(Command::Serve);
    };
    match first.as_str() {
        "serve" => parse_serve(rest),
        "create-admin" => create_admin::parse_create_admin(rest),
        "create-user" => create_user::parse_create_user(rest),
        "reset-link" => reset_link::parse_reset_link(rest),
        "-h" | "--help" => Ok(Command::Help(USAGE)),
        other => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    }
}

/// The `serve` command line: no arguments (or a help flag).
fn parse_serve(args: &[String]) -> Result<Command, String> {
    if args.is_empty() {
        return Ok(Command::Serve);
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(Command::Help(USAGE));
    }
    Err(format!(
        "`serve` takes no arguments (bare `wired-be` serves)\n\n{USAGE}"
    ))
}

/// Reads the new account's password from standard input: the first line,
/// with the trailing newline (and carriage return) trimmed.
///
/// Empty input stays empty and is refused by the registration validation
/// below, like any too-short password.
///
/// # Errors
///
/// Any [`std::io::Error`] from reading standard input.
pub fn read_password_from_stdin() -> Result<String, std::io::Error> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map(drop)?;
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `&str` slice as the owned argument list the parser reads.
    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// No arguments is `serve`, the shape that starts the server.
    #[test]
    fn no_arguments_serves() {
        assert_eq!(parse_args(&argv(&[])), Ok(Command::Serve));
    }

    /// The explicit `serve` command also serves, and `serve` with a help
    /// flag prints the top-level usage.
    #[test]
    fn serve_command_and_its_help() {
        assert_eq!(parse_args(&argv(&["serve"])), Ok(Command::Serve));
        assert_eq!(
            parse_args(&argv(&["serve", "--help"])),
            Ok(Command::Help(USAGE))
        );
        assert!(
            parse_args(&argv(&["serve", "--port", "1"])).is_err(),
            "serve takes no arguments"
        );
    }

    /// `-h`/`--help` as the command itself prints the usage.
    #[test]
    fn help_flags_print_usage() {
        assert_eq!(parse_args(&argv(&["--help"])), Ok(Command::Help(USAGE)));
        assert_eq!(parse_args(&argv(&["-h"])), Ok(Command::Help(USAGE)));
        assert_eq!(
            parse_args(&argv(&["create-admin", "--help"])),
            Ok(Command::Help(CREATE_ADMIN_USAGE))
        );
    }

    /// An unknown first argument is refused with the usage in its message.
    #[test]
    fn unknown_command_is_refused() {
        let err = parse_args(&argv(&["frobnicate"])).unwrap_err();
        assert!(err.contains("frobnicate"), "the error names it: {err}");
        assert!(err.contains(USAGE), "the error carries the usage: {err}");
    }
}
