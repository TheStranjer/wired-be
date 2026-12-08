//! The `reset-link` command: issue a password reset token for a local
//! account and hand back the frontend link, sending no email.

use crate::{
    api::password_reset::frontend_link,
    error::{AppError, AppResult},
    models::{password_reset::create_for_user, user::admin::get_by_nickname_or_id},
    state::AppState,
};

use super::Command;

/// The `reset-link` help text, printed by `wired-be reset-link --help`.
pub const RESET_LINK_USAGE: &str = "\
wired-be reset-link — print a password reset link for a local account

USAGE:
    wired-be reset-link NICKNAME_OR_ID

ARGUMENTS:
    NICKNAME_OR_ID    The local account's nickname, or its id

OPTIONS:
    -h, --help        Print this help

Issues a password reset token, the same kind
`GET /api/v1/pleroma/admin/users/{nickname}/password_reset` mints, and
prints `{FRONTEND_BASE_URL}/password_reset/{token}` to standard output.
No email is sent. The link is a live credential until it is used or
expires (`PASSWORD_RESET_TTL_SECS`): hand it over privately.
";

/// The argument of `reset-link`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetLinkArgs {
    /// The nickname or id of the local account.
    pub target: String,
}

/// The `reset-link` argument list: exactly one non-blank nickname or id.
pub(super) fn parse_reset_link(args: &[String]) -> Result<Command, String> {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(Command::Help(RESET_LINK_USAGE));
    }
    if let Some(flag) = args.iter().find(|arg| arg.starts_with('-')) {
        return Err(format!(
            "unknown flag `{flag}` for reset-link\n\n{RESET_LINK_USAGE}"
        ));
    }
    let Some((target, rest)) = args.split_first() else {
        return Err(format!(
            "reset-link requires a nickname or id\n\n{RESET_LINK_USAGE}"
        ));
    };
    if !rest.is_empty() {
        return Err(format!(
            "reset-link takes exactly one nickname or id\n\n{RESET_LINK_USAGE}"
        ));
    }
    if target.trim().is_empty() {
        return Err(format!(
            "reset-link requires a non-blank nickname or id\n\n{RESET_LINK_USAGE}"
        ));
    }
    Ok(Command::ResetLink(ResetLinkArgs {
        target: target.clone(),
    }))
}

/// Issues a reset token for the local account `target` and returns its frontend link.
///
/// `target` is a nickname or an account id. The link carries the plaintext
/// token, so the caller must not log it.
///
/// # Errors
///
/// [`AppError::NotFoundMessage`] naming `target` when no local account
/// matches (a remote account does not count), or the database failure.
pub async fn reset_link(state: &AppState, target: &str) -> AppResult<String> {
    let found = get_by_nickname_or_id(&state.db, target)
        .await?
        .filter(|user| user.local.get())
        .ok_or_else(|| AppError::NotFoundMessage(format!("no local account `{target}`")))?;
    let issued = create_for_user(&state.db, found.id).await?;
    Ok(frontend_link(&state.config, &issued.token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{USAGE, parse_args};

    /// One `&str` slice as the owned argument list the parser reads.
    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// The target of a successful parse.
    fn target_of(args: &[&str]) -> String {
        match parse_args(&argv(args)) {
            Ok(Command::ResetLink(parsed)) => parsed.target,
            other => panic!("expected ResetLink, got {other:?}"),
        }
    }

    /// A nickname parses as the target.
    #[test]
    fn nickname_is_the_target() {
        assert_eq!(target_of(&["reset-link", "alice"]), "alice");
    }

    /// An id parses as the target.
    #[test]
    fn uuid_is_the_target() {
        let id = "0190b8e2-7c3a-7d4e-8f1a-123456789abc";
        assert_eq!(target_of(&["reset-link", id]), id);
    }

    /// No target is refused, naming what is required.
    #[test]
    fn missing_target_is_refused() {
        let err = parse_args(&argv(&["reset-link"])).unwrap_err();
        assert!(err.contains("requires"), "the error says so: {err}");
        assert!(err.contains(RESET_LINK_USAGE), "the error has usage: {err}");
    }

    /// Two targets are refused.
    #[test]
    fn two_targets_are_refused() {
        let err = parse_args(&argv(&["reset-link", "a", "b"])).unwrap_err();
        assert!(err.contains("exactly one"), "the error says so: {err}");
    }

    /// A blank target is refused.
    #[test]
    fn blank_target_is_refused() {
        let err = parse_args(&argv(&["reset-link", "  "])).unwrap_err();
        assert!(err.contains("non-blank"), "the error says so: {err}");
    }

    /// An unknown flag is refused and named.
    #[test]
    fn unknown_flag_is_refused() {
        let err = parse_args(&argv(&["reset-link", "--force", "a"])).unwrap_err();
        assert!(err.contains("--force"), "the error names the flag: {err}");
    }

    /// A help flag anywhere prints the command's usage.
    #[test]
    fn help_flags_print_usage() {
        assert_eq!(
            parse_args(&argv(&["reset-link", "--help"])),
            Ok(Command::Help(RESET_LINK_USAGE))
        );
        assert_eq!(
            parse_args(&argv(&["reset-link", "a", "-h"])),
            Ok(Command::Help(RESET_LINK_USAGE))
        );
    }

    /// The top-level usage lists the command.
    #[test]
    fn top_level_usage_lists_the_command() {
        assert!(USAGE.contains("reset-link"));
    }
}
