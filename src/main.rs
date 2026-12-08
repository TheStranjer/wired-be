//! Program entry point: parse the command line, then either serve or run
//! an account command (`create-admin`, `create-user`, `reset-link`). Logic lives in
//! [`wired_be::cli`] and the library so the binary stays a thin dispatch.

use std::{error::Error, io::Write as _, sync::Arc};

use sqlx::postgres::PgPoolOptions;
use tracing::info;
use tracing_subscriber::EnvFilter;
use wired_be::{
    cli::{self, Command},
    config::Config,
    run_migrations, serve,
    state::AppState,
};

/// Installs a `tracing-subscriber` formatter filtered by `RUST_LOG`, defaulting to `info`.
///
/// With `to_stderr` the log goes to standard error, leaving standard
/// output to the command's own result (a generated password).
fn init_tracing(to_stderr: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if to_stderr {
        builder.with_writer(std::io::stderr).init();
    } else {
        builder.init();
    }
}

/// Reads the process arguments (without the program name).
fn arguments() -> Vec<String> {
    std::env::args().skip(1).collect()
}

/// Writes `text` to standard output; the help texts and a generated
/// password are the only stdout this CLI produces, everything else rides
/// on `tracing`.
///
/// # Errors
///
/// Any [`std::io::Error`] from the write or the flush.
fn print_stdout(text: &str) -> Result<(), std::io::Error> {
    let stdout = std::io::stdout();
    let mut sink = stdout.lock();
    sink.write_all(text.as_bytes()).map(drop)?;
    sink.flush().map(drop)
}

/// Connects with the environment's configuration and applies pending
/// migrations (the same way [`serve`] does, so the account commands work
/// on a fresh database).
///
/// # Errors
///
/// The configuration, connection or migration failure.
async fn connect_state() -> Result<AppState, Box<dyn Error + Send + Sync>> {
    let config = Arc::new(Config::from_env()?);
    let db = PgPoolOptions::new().connect(&config.database_url).await?;
    run_migrations(&db).await?;
    Ok(AppState::new(db, config))
}

/// The `create-admin` command: connect, read the password from standard
/// input and run [`cli::create_admin`]. The created account is written to
/// the log; nothing else is printed.
///
/// # Errors
///
/// The configuration, connection, migration, stdin or creation failure
/// that stopped the bootstrap.
async fn run_create_admin(args: cli::CreateAdminArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    let state = connect_state().await?;
    let password = cli::read_password_from_stdin()?;
    let user = cli::create_admin(&state, &args, &password).await?;
    info!(nickname = %user.nickname, %user.id, "admin account created");
    Ok(())
}

/// The `create-user` command: connect, resolve the password (standard
/// input, or a generated one) and run [`cli::create_user`]. A generated
/// password is printed to standard output once, and only then; the log
/// never sees it.
///
/// # Errors
///
/// The configuration, connection, migration, stdin, creation or output
/// failure that stopped the command.
async fn run_create_user(args: cli::CreateUserArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    let state = connect_state().await?;
    let password = cli::resolve_password(&state, args.password)?;
    let user = cli::create_user(&state, &args, &password).await?;
    info!(nickname = %user.nickname, %user.id, "user account created");
    if args.password == cli::PasswordSource::Generated {
        print_stdout(&format!("{password}\n"))?;
    }
    Ok(())
}

/// The `reset-link` command: connect, issue a reset token for a local
/// account and print its frontend link to standard output.
///
/// The link is a live credential: only standard output sees it, never the
/// log or an error message.
///
/// # Errors
///
/// The configuration, connection, migration, lookup or output failure
/// that stopped the command.
async fn run_reset_link(args: cli::ResetLinkArgs) -> Result<(), Box<dyn Error + Send + Sync>> {
    let state = connect_state().await?;
    let link = cli::reset_link(&state, &args.target).await?;
    info!(target = %args.target, "password reset link issued");
    print_stdout(&format!("{link}\n"))?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    // A `.env` file is optional; real environment variables take precedence.
    if let Err(err) = dotenvy::dotenv()
        && !err.not_found()
    {
        return Err(err.into());
    }
    let command = cli::parse_args(&arguments())?;
    init_tracing(matches!(
        command,
        Command::CreateUser(_) | Command::ResetLink(_)
    ));
    match command {
        Command::Serve => serve(Config::from_env()?).await?,
        Command::CreateAdmin(args) => run_create_admin(args).await?,
        Command::CreateUser(args) => run_create_user(args).await?,
        Command::ResetLink(args) => run_reset_link(args).await?,
        Command::Help(text) => print_stdout(text)?,
    }
    Ok(())
}
