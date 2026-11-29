# AGENTS.md

Rules for anyone (human or AI) changing this codebase.

## The gate, and what you do before it

`scripts/ci.sh` runs every check: a tracked-file length gate, a duplicate migration version gate, `cargo fmt --check`, Clippy, the whole test suite, and rustdoc with warnings denied. It takes 10–20 minutes. It keeps going after a failure, so one run reports everything that's broken, and it exits 0 only when all checks pass. `.github/workflows/ci.yml` runs this same script. To add a check, add it to the script, not the workflow.

**The gate runs at the end, and not by you.** The harness runs it after you finish (CI runs it again on the push). A change is only done when that run is green, but **you never compile, test or lint the code yourself**: no `scripts/ci.sh`, no `cargo check`, `cargo build`, `cargo test`, `cargo clippy` or `cargo doc`, filtered or not. Every worktree on this machine shares one build directory and one build lock, so each of those runs stalls every other agent; the gate does all of it anyway.

Your job is to make that run pass the first time, by reading rather than running:

1. **Do not build or run tests.** Write the tests your change needs (see "Testing") and reason through the code you changed and its callers instead of compiling it. If a change is wide (a shared helper, `AppState`, the router, a migration), read the areas that depend on it before you finish.
2. **Do not run Clippy.** The harness runs it as part of the gate. Write code that satisfies the lints (see "Linting"); if the gate hands you diagnostics, fix them.
3. **Keep files within the length limit, but do not measure it.** The harness runs `wc -l` on every tracked file as part of the gate, and you must not run it yourself. No tracked file may exceed 1,000 lines (`Cargo.lock` is exempt as generated); new code should aim for ≤500. If a file you changed is getting long, split it into submodules, never add an exemption.
4. **Run `cargo fmt` once** before you finish.

A failure you didn't predict is expected to turn up in the gate. If the harness hands you a failing gate output, fix what it reports and finish; the harness runs the gate again.

## Commands you may run

You may run only the commands in the allowlist below, from the repository root. Anything not listed is forbidden; if you think you need one, stop and say so instead of improvising. Where a dedicated file-read or search tool exists, use it instead of the shell equivalents.

### Allowlist

| Purpose | Allowed |
|---|---|
| Format | `cargo fmt`, `cargo fmt --check` |
| Dependencies | `cargo add <crate>` |
| Migrations | `sqlx migrate add <name>`, the only way to create one (see "Database and configuration") |
| Move and delete files | `mv`, `rm`, `git mv`, `git rm`, inside the repository |
| Read files (if no tool exists) | `ls`, `cat`, `head`, `tail` (never `-f`), `diff`, `find` (read-only), `grep`/`rg` |
| Git, read-only | `git status`, `git diff`, `git log`, `git show`, `git branch` |
| Git, write | `git switch -c <branch>`, `git add <paths>`, `git commit` |
| Inspect the dev database | `psql "$DATABASE_URL" -c '<single SELECT>'`, read-only |

Everything else is forbidden. The gate (`scripts/ci.sh`) and every command that compiles the crate (`cargo check`, `cargo build`, `cargo test`, `cargo clippy`, `cargo doc`) are the harness's to run, not yours. In particular, never run:

- **Process hunting or control**: `pgrep`, `pkill`, `kill`, `killall`, `ps`, `top`, `lsof`, `fuser`, `jobs`, `wait`. `pgrep -f <text>` and `ps | grep <text>` match their *own* command line, so they always find something and any loop around them never ends. You don't need to find processes because you never start any (see below).
- **Sleeping and polling**: `sleep`, `timeout`, `watch`, `tail -f`, `while`/`until`/`for` loops that re-check a condition, and any retry loop. Never wait for time to pass.
- **Background or long-lived processes**: `&`, `nohup`, `disown`, `setsid`, `screen`, `tmux`, `cargo run`, `cargo watch`, starting the server, starting PostgreSQL, `docker`, `systemctl`. Every command runs in the foreground, once, and finishes by itself. Test the app with `tower::ServiceExt::oneshot`, not a running server.
- **Network and system changes**: `curl`, `wget`, `ssh`, `sudo`, `apt`, `pacman`, `pip`, `npm`, `rustup`, `cargo install`, editing anything outside the repository.
- **Destructive or history-rewriting commands**: `cargo clean`, `git push`, `git reset --hard`, `git checkout -- <path>`, `git clean`, `git stash`, `git rebase`, `git commit --amend`, `--force`, `--no-verify`, `sqlx database drop`, `psql` with anything but a `SELECT`.
- **Escape hatches**: `eval`, `bash -c`, `sh -c`, `xargs` into other commands, `python`/`perl`/`node` one-liners, and `sed -i`/`awk` to edit files. Edit files with the editing tool.

### Running commands

- **Run each command once and read its whole output.** Don't re-run the same command to "check again" or hoping the result changes.
- **Nothing in the background.** No `run_in_background`, no `&`, no detached or backgrounded shell sessions. A foreground command that doesn't return is hung, so stop and report it rather than polling around it.
- **Two strikes.** If the same fix fails twice, stop and report what you tried and what the output said. Don't try a third variation of the same idea and never work around a block with a command from the forbidden list.
- **Don't weaken the gate.** Never edit `scripts/ci.sh`, `.github/workflows/ci.yml`, `clippy.toml` or the `[lints]` table to make a failure go away; never `#[ignore]`, delete or loosen a failing test to get green; fix the code.
- **Stay in the repo.** Don't create files outside it, and don't leave scratch files in it. Commit only when asked.
- **Non-interactive only.** Never run a command that waits for input or opens an editor (`git commit` needs `-m`).

## Testing

- Never sleep (`std::thread::sleep`, `tokio::time::sleep`) in a test to wait for a job, expiry, token or timeout to elapse. Make time controllable instead: take a timestamp or clock as a parameter, back-date rows in the database (`expires_at` in the past), or call the job's run function directly. If a test must wait for an async effect, await the specific future or channel that signals it, with a bounded `tokio::time::timeout` as a failsafe, never a fixed delay.
- Every code path you add or change must be covered by tests: success paths, error paths, and edge cases.
- Don't run tests, filtered or not: the gate runs the whole suite (see "The gate, and what you do before it"). If it reports a failing test, fix the code or the test it names.
- A test that needs the database takes a slot from the fixture in `src/test_db.rs`
  (decision 13) — `let db = common::test_db().await;` in `tests/`,
  `crate::test_db::test_db().await` in `src/` — and keeps `db` alive while its
  pool is used. Do not use `#[sqlx::test]`: it creates, migrates and drops a
  database per test, serialized behind one global lock, which is most of the
  suite's wall time. The fixture migrates a template once per fingerprint,
  copies it per slot, leases slots with advisory locks and `TRUNCATE`s a slot
  when it hands it over.
- Because a slot is shared by the tests that run after you, a test must leave
  the schema alone: `TRUNCATE` clears rows, not a `DROP TABLE`. A test that
  changes the schema makes the next lease of its slot rebuild the database from
  the template, which is correct but slow.
- Keep `#[tokio::test]` on the current-thread runtime (the default), like the
  fixture's own tests; use `flavor = "multi_thread"` only when a test really
  needs it.

## Linting

- `cargo clippy --locked --all-targets --all-features` must pass with zero warnings or errors; the gate enforces it. **You never run Clippy**; the harness does. If the gate hands you diagnostics, fix every one in a file you added or changed. A diagnostic in a file you didn't touch is either caused by your change (fix it) or already there (don't chase it; name it in your final report).
- Fix the code, never the linter. Do not loosen lint settings:
  - no `#[allow(...)]` / `#[expect(...)]` to silence a lint,
  - no removing or downgrading lints in `Cargo.toml` `[lints]`,
  - no raising thresholds in `clippy.toml`.
- Making lints stricter is welcome.
- Run `cargo fmt` before committing.

### Lints that bite

`pedantic`, `nursery` and many `restriction` lints are `deny` in `Cargo.toml`, and `clippy.toml` sets strict thresholds. These are the ones that have cost CI rounds. Check your diff against each before you finish.

- **First doc paragraph** (`too_long_first_doc_paragraph`): the first paragraph of every `///` is one short sentence on one line. Put a blank `///` line after it, then the detail.
- **More than 5 parameters** (`too_many_arguments`, threshold 5 in `clippy.toml`; `self` counts): group them into a struct, the way the existing request/params types are grouped. Also at most 1 `bool` parameter (`max_fn_params_bools`), and functions stay under 80 lines.
- **Unused results** (`unused_results`, rustc): a statement that yields a non-`()` value is an error. Never write `let _ =` (`let_underscore_untyped` and `let_underscore_must_use` are denied too), and never `.ok();` (`unused_result_ok`). Bind the value to a named variable and use it (`let deleted = query.execute(pool).await?.rows_affected();`), or turn it into `()` the way the repo does: `.execute(executor).await.map(drop)?;`. For builder chains that return `&mut Self`, bind with a type: `let _bound: &mut _ = builder.push_bind(x);` (see `src/pagination.rs`).
- **`impl Trait` parameters** (`impl_trait_in_params`): use a named generic, e.g. `fn f<'e, E: PgExecutor<'e>>(executor: E)` or `where E: Executor<'e, Database = Postgres>` as in `src/models/endorsement.rs`.
- **String slicing** (`string_slice`): no `s[a..b]` on a `str`. Use `split_once`, `strip_prefix`, `char_indices` or `get(a..b)`. Slices of `[T]` are caught by `indexing_slicing`; use `get`, `first`, `split_at_checked` or iterators there.
- **Long tuple types** (`type_complexity`, threshold 150): give the type a `type` alias (as `StoredActivity` in `src/models/activity.rs`) or a small struct.
- **Unused imports:** when you delete the last use of an item, delete its `use` in the same edit, and re-read the import block of every file you trimmed. `warnings` is `deny`, so a stale import fails the gate.

## Database and configuration

- PostgreSQL is the only database. Use `sqlx` with its Postgres driver; don't add other database backends or ORMs.
- Schema changes go in `sqlx` migrations under `migrations/` (`sqlx migrate add <name>`), never ad-hoc SQL run by hand.
- Never write a migration's version by hand. `sqlx migrate add` stamps it from the clock, so migrations written on different branches practically never collide; a hand-picked round number like `20261123150000` can, and two migrations with one version break every database setup once both land. If `sqlx` is not found, stop and report it instead of making up a version. The gate fails when two migrations share a version.
- Configuration comes only from environment variables, parsed in `src/config.rs`. To add a setting: add it to `Config`, give it a test, and document it in `.env.example` and the `README.md` table.
- This repo will be public. Never commit secrets, real credentials, or `.env`. Don't log or `Debug`-print secrets (see the redacting `Debug` impl on `Config`).
- Tests must not mutate the process environment. Pass values in through `Config::from_lookup` instead.

## Conventions

These are community conventions, not compiler rules. Follow them anyway.

### Formatting

- `rustfmt` is the only authority on formatting: 4-space indents, no tabs, max width 100. Don't hand-format or argue with it.
- Imports: one `use` block per group, in this order with a blank line between groups: `std`/`core`, external crates, then `crate::`/`super::`. Let `rustfmt` sort within groups.
- Import traits only for their methods as `use foo::Trait as _;`.

### Naming

| Thing | Style | Example |
|---|---|---|
| Files, directories, modules | `snake_case` | `src/api/statuses.rs` |
| Functions, methods, variables | `snake_case` | `fn fetch_account` |
| Types, traits, enum variants | `UpperCamelCase` | `struct AppState`, `enum Visibility { Public }` |
| Constants, statics | `SCREAMING_SNAKE_CASE` | `const BIND_ADDR` |
| Crate name in `Cargo.toml` | `kebab-case` | `wired-be` (referenced in code as `wired_be`) |

- Acronyms are one word: `HttpClient`, `ActivityPubId`, `Json`, not `HTTPClient`.
- Conversions: `as_*` (cheap borrow), `to_*` (expensive or owned copy), `into_*` (consumes `self`).
- Getters drop `get_`: `fn name(&self)`, not `fn get_name(&self)`.
- Constructors are `new` (or `with_*`/`from_*`); prefer `impl From<T>` over ad-hoc `from_t` functions.

### Project layout

- `src/main.rs` stays thin: read config, build the app, start the server. Logic lives in `src/lib.rs` and its modules so integration tests can import it.
- Module files: use `src/foo.rs` plus `src/foo/bar.rs`. Don't use the old `src/foo/mod.rs` style.
- Unit tests go at the bottom of the file they test, in `#[cfg(test)] mod tests { use super::*; ... }`.
- Integration tests (exercise the whole router over HTTP) live in one test crate: `tests/api/main.rs` is its root and declares one `mod <area>;` per area file `tests/api/<area>.rs`; shared test helpers go in `tests/api/common.rs`. Cargo compiles every *top-level* `tests/*.rs` file as its own test binary that statically links the whole crate and all dependencies, so each extra top-level file costs a full relink on every `src/` change and a private copy of the debuginfo. One crate means one binary and one link. Add a new area as a module of `tests/api/` (and a `mod` line in `tests/api/main.rs`); never as a new top-level `tests/*.rs`.
- Commit `Cargo.lock` (this is an application).
- Any work that adds or changes a protocol starts with `docs/ADDING_A_PROTOCOL.md` (and decision 18 of `docs/ARCHITECTURE.md`).

Target layout as the project grows:

```text
src/
  main.rs         # entry point only
  lib.rs          # declares modules, exposes `app(state) -> Router`
  config.rs       # settings, loaded from env/files
  state.rs        # AppState (shared DB pool, config, HTTP client, ...)
  error.rs        # AppError + `impl IntoResponse for AppError`
  api.rs          # composes the routers below
  api/
    mastodon.rs   # /api/v1, /api/v2 (Mastodon-compatible client API)
    pleroma.rs    # /api/pleroma (Pleroma extensions)
    activitypub.rs# inboxes, outboxes, actors, objects
    well_known.rs # /.well-known/webfinger, nodeinfo, host-meta
  models/         # domain types and DB access
tests/
  fixtures/      # sample actors, included by src/ unit tests
  api/
    main.rs      # the one integration-test crate: `mod`s every file below
    common.rs    # shared HTTP test harness
    <area>.rs    # one module per API area (accounts.rs, ...)
```

### Releases and versioning

Releases are cut by tooling that lives outside this repository. Each release is one **release commit** on `master`, tagged `vX.Y.Z` and published as a GitHub release with signed binaries.

- The `version` in `Cargo.toml` (and the `wired-be` entry in `Cargo.lock`) changes only in release commits. Never change it in a ticket. Code reads it through `env!("CARGO_PKG_VERSION")`, never as a literal.
- `releases/` belongs to the release tooling: `vX.Y.Z.md` are the notes of each release, and `allowed_signers` holds the key that signs release tags and checksums. Never create, edit or delete files there.
- Commit trailers: a release commit carries `Release: vX.Y.Z` and `Release-Kind: <kind>`. A `Release: skip` trailer marks a commit that does not warrant a release by itself. Don't add either unless asked.

### Axum specifics (v0.8)

Older Axum examples, and much model training data, use v0.6/0.7 syntax. Check `Cargo.toml` for the version actually in use.

- Path parameters are `/{id}` and wildcards are `/{*rest}`. The old `/:id` and `/*rest` syntax panics at startup.
- Custom extractors implement `FromRequestParts`/`FromRequest` as plain `async fn`. No `#[async_trait]`.
- Handlers are `async fn`s taking extractors and returning `impl IntoResponse` or `Result<T, AppError>`.
- At most one extractor may consume the body (`Json`, `Form`, `Bytes`, `String`, `Request`), and it must be the **last** argument.
- Shared state: one `#[derive(Clone)] struct AppState`, holding `Arc`s or cheap-to-clone handles, passed with `Router::with_state` and read with the `State<AppState>` extractor. Don't use globals or `Extension` for app state.
- Each API area exposes a `fn router() -> Router<AppState>`, composed with `.nest("/api/v1", ...)` / `.merge(...)`.
- Errors: one `AppError` type implementing `IntoResponse`, so handlers can use `?`. Don't `unwrap` in handlers (Clippy forbids it anyway).
- Middleware (tracing, timeouts, CORS, body limits) comes from `tower`/`tower-http` layers via `.layer(...)`, not hand-rolled.
- Test handlers without a network socket: build the router and call `tower::ServiceExt::oneshot` (see the tests in `src/main.rs`).

### API only

- The backend renders no HTML and serves no frontend. Browser-facing flows redirect to `FRONTEND_BASE_URL`; do not add `text/html` responses. `tests/api/route_inventory.rs` fails when a route without path parameters answers an `Accept: text/html` request with `text/html`.

### Translated text

- English in `src/i18n/locales/en.json` is the source and the fallback. It is the only catalog file anyone edits.
- Never hand-edit `es.json`, `ru.json`, `ja.json`, `zh-Hans.json` or `de.json`: `.github/workflows/prism.yml` owns them and rewrites them after each change to `en.json` lands on master. A hand-made translation goes in `.prism/exceptions.json`.
- Target files lag the source until Prism runs. No test may require a target file to have every key the source has, because a source change must never turn CI red.
- Catalog shape: nested objects, no root locale key, `lower_snake` keys, alphabetical within each object, one top-level namespace per area (for example `mail`, `push`).
- Messages are whole sentences with named placeholders written `{lower_snake}`. Never build a sentence by joining several translated fragments, because word order differs between languages. There is no plural or select syntax.
- Code words a message with `crate::i18n::t(locale, "area.key", &[("name", value)])`.

### Errors, docs, misc

- Return `Result`; don't panic in non-test code. Prefer `?` to `match`ing on errors only to re-wrap them.
- Every item, public or private, gets a `///` doc comment (enforced). Module-level docs use `//!`.
- Prefer borrowing (`&str`, `&[T]`) in parameters over owned `String`/`Vec<T>` unless the function needs ownership.
- Add dependencies with `cargo add`, not by hand-editing version numbers.
