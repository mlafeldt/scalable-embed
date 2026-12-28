# scalable-embed

Unofficial Rust library for Scalable Capital, for use in other apps such as a
desktop app. It is a fork of [Scalable CLI](https://github.com/ScalableCapital/scalable-cli)
and is not affiliated with or supported by Scalable Capital. For the official
CLI, use the upstream releases.

The fork adds an embedding API with the CLI's login and session handling and
two ways to use them:

- **Read** with GraphQL queries of your own (`query`), fetching what a screen
  needs in one request.
- **Trade and make other changes** with CLI commands run in-process (`run`).
  They return the same JSON `data` that `sc <command> --json` prints and keep
  the CLI's behavior, including the two-step trade and savings-plan
  confirmation flows.

An app can also offer the whole CLI as a subcommand of its own (`run_cli`).

The terminal example is a small app built on the library. It shows a portfolio
and its holdings, and logs in from a dialog, here with made-up data:

![The terminal example showing a portfolio's total, today's change and its holdings ranked by today's return](screenshots/terminal.png)

![The terminal example's login dialog showing a device code to confirm in the browser](screenshots/terminal-login.png)

## Usage

```toml
[dependencies]
scalable-embed = { git = "https://github.com/mlafeldt/scalable-embed" }
```

```rust
use std::sync::atomic::AtomicBool;
use scalable_embed::{Client, LoginEvent, Options};
use serde_json::json;

let mut client = Client::new(Options::new(app_config_dir, "com.example.myapp")?)?;
if !client.is_logged_in()? {
    let cancel = AtomicBool::new(false);                   // set it to cancel
    client.login(&cancel, |event| {
        if let LoginEvent::DeviceCode(prompt) = event {
            show_code_and_open_browser(&prompt.user_code, prompt.url());
        }
    })?;
}

// Read: a query of your own.
let ids = client.broker_ids(None)?;
let data = client.query(
    "BrokerValuation",
    "query BrokerValuation($accountId: ID!, $portfolioId: ID!) {
       account(id: $accountId) {
         brokerPortfolio(id: $portfolioId) {
           valuation(includeYearToDate: false) { valuation }
         }
       }
     }",
    json!({"accountId": ids.account_id, "portfolioId": ids.portfolio_id}),
)?;

// Change: any sc command. This one only previews the order; repeating it
// with --confirm and the ID from the preview submits it.
let buy = ["broker", "trade", "buy", "--isin", "IE00B4L5Y983", "--amount", "100"];
let preview = client.run(buy)?;
```

A complete program lives in `embed/examples/terminal/`: a minimal terminal app
built with [ratatui](https://ratatui.rs). It shows the portfolio total, and its
change and the holdings ranked by their return over a timeframe picked with Tab.
It fetches all of it with one `query` at startup, every 10 seconds and on
refresh, and logs in from a dialog:

```bash
cd embed
cargo run --example terminal
```

Pass `--file-session` to keep the session in a file instead of the keychain.

`query` sends a GraphQL query of your own, with the session, request signing and
token refresh handled as for commands. `broker_ids` gives the account and
portfolio IDs most queries need, `query_as::<T>` deserializes the result into
your own serde type, and `decimal` and `Timeframe` help write that type. The
backend rate-limits requests (`RATE_LIMITED`), so fetch in one query what takes
several commands, such as per-holding returns, which `broker quote` fetches one
security at a time. Upstream's queries, most in `src/broker_queries.rs` and
`src/broker/`, show what the API offers. Upstream doesn't maintain your queries,
so an API change breaks them without a failing test.

`run` runs any `sc` command except `login` and returns its raw JSON;
`run_as::<T>` deserializes it into your own serde type. Commands can read too,
but each is a request of its own, and upstream may change their JSON.

`run_cli` runs an `sc` command as the CLI does, with its terminal output,
prompts and exit codes, but with the app's storage and config. An app can offer
the whole CLI as a subcommand of its own this way, e.g. `myapp sc login`:

```rust
#[derive(clap::Subcommand)]
enum Command {
    /// Scalable CLI commands, with myapp's session
    #[command(disable_help_flag = true)]
    Sc {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
}

// Never returns: it exits with sc's exit code.
Command::Sc { args } => scalable_embed::run_cli(options, args),
```

Its usage, help, hints and `--version` still say `sc`, as upstream writes them.

### Why reads and changes take different paths

The API would accept both as GraphQL. The library splits them because a mistake
costs differently on each side:

- **A wrong query shows a wrong number.** So reads are free-form. Upstream's
  read commands are shaped for the CLI's output: a screen that combines several
  of them needs several requests and soon hits the rate limit, where one query
  fetches exactly its fields.
- **A wrong mutation places a wrong order.** In the CLI an order is not one
  call but a preview with its checks and disclosures, a confirmation ID that
  expires, and only then the submit, within the trade controls you configure
  (allowed and denied ISINs, a maximum order amount). A mutation of your own
  would skip all of that, and you could only test it by placing orders. So
  `query` rejects mutations, and commands are the only way to change the
  account.

Upstream maintains the commands' order flow, so merging a release brings its
changes along. Nobody maintains your queries but you, which is acceptable for
reading and not for trading.

`err.next_step()` tells an app what to do about an error:

- `Login`: there is no session, or it can't be refreshed anymore
  (`err.needs_login()` says the same).
- `Wait(after)`: the backend rate-limited the request, and asked to wait
  `after` if it said how long.
- `Retry`: the network or the backend failed (a network error, a response
  cut off or timed out, a 5xx, a read it answered with an
  `INTERNAL_SERVER_ERROR`, `backend_graphql_error`, or a retirement overview in
  a shape upstream doesn't expect), the login issuer was unavailable for a
  session refresh, the Mac is locked, or another trade operation was active as
  `broker trade reset` ran, so the same request may succeed later. A command
  that changes the account may have gone through, so check its outcome before
  repeating it.
- `Stop`: it fails the same way until the request, the account or the app's
  config changes, such as on a 4xx, other GraphQL errors, invalid input or
  `data` that doesn't fit your type. Show the error instead of retrying. It is
  also the step when a session refresh found the session replaced by another
  login with another identity or mode (`session_changed`), since a retry would
  run with that session, when a logout left the session that another login
  saved meanwhile (`logout_superseded`), since a retry would end that login,
  and when another trade operation was active as a trade was confirmed
  (`trade_submission_busy`): find out how it ended before confirming again.

`next_step()` follows upstream's classification, which a release can change as
upstream learns which errors time fixes.

For details, errors carry the code `sc --json` reports (`err.code()`), such as
`no_session`, `rate_limited` or `network_error`, the wait a rate limit asked for
(`err.retry_after()`), the HTTP status the GraphQL endpoint refused a request
with (`err.http_status()`), the backend's GraphQL errors
(`err.graphql_errors()`), with each one's `message()`, `code()`
(`extensions.code`), `validation_error_code()` (`validationErrors.errorCode`)
and `json()`, and what a failed connection came down to
(`err.network_cause()`), such as `operation timed out`, where the message
leads with what the request was for. Upstream assigns most codes by its
commands' error messages, so a `query` of your own fails with few of them
besides the session's:
`invalid_input`, `network_error`, `rate_limited`, `backend_http_error`,
`backend_graphql_error` and `internal_error`, the last for other GraphQL errors
or `data` that doesn't fit your type.

`decode_response` gives what `query` returns when the backend answers with a
GraphQL response body: its `data`, or the error its `errors` fail it with. A
stand-in for `Client` in your tests can then answer with responses recorded
from the backend.

- Use an app-specific `config_dir` and `keyring_service` so the app and the
  `sc` CLI never overwrite each other's session or signing key. The service
  also namespaces the Secure Enclave key when that backend is selected.
- `Options::new` reads `config.toml` from `config_dir` as `sc` reads its own,
  so upstream's settings, such as its `[trade_controls]`, apply to `run` and
  `run_cli`. The signing key stays the app's to pick: a file that sets
  `signing_key_backend` or `[auth.pkcs11]` fails `Options::new`. Change
  `options.config` afterwards to override the file, and clone the options for
  each further `Client`, so they share one read of it.
- Calls block. In async UIs, run them on a blocking thread; calling them
  directly inside an async runtime panics. The example gives the client its
  own thread and polls for replies.
- On macOS, every rebuild of an unsigned binary asks again for access to the
  session in the keychain. Pass `--file-session` to the example while
  developing to avoid that.
- The library authenticates as the official CLI (same OAuth client and API
  endpoint). Scalable can change or restrict these at any time.

## Security

Out of the box, this library is less secure than the official CLI. On macOS,
the official CLI keeps the key that signs every API request in the Secure
Enclave, where it cannot be copied off the device. This library stores that key
by default as a file readable only by your user account, in the app's
`config_dir`. The session token goes to the OS keychain, as with the official
CLI. Anything running as your user that can read both can use your Scalable
session.

To use the Secure Enclave instead, set
`options.config.auth.signing_key_backend = DpopKeyBackend::SecureEnclave`. It
fails in unsigned builds with OSStatus -34018 (missing keychain entitlement). An
app signed with keychain entitlements should work, but this is untested.

## Layout

The repository is upstream's code plus a few additions. The root package keeps
upstream's name, `scalable-cli`, so merging upstream releases doesn't conflict
in `Cargo.toml` or `Cargo.lock`. The `scalable-embed` crate in `embed/`
re-exports its `embed` module under the library's own name and holds what
needs none of upstream's code: the query helpers and the example, which can add
dependencies without touching the root `Cargo.lock`.

Cargo finds `scalable-embed` in `embed/` by name when the repository is a git
dependency, and its `scalable-cli = { path = ".." }` resolves within the same
checkout, so both come from one commit.

New code lives in `src/embed.rs`, `src/embed/`, `embed/` and `tests/embed.rs`.
This README and its screenshots live in `.github/`, so GitHub shows it instead
of upstream's `README.md`. Changes to upstream files are limited to these hooks:

| File | Change |
| --- | --- |
| `src/lib.rs` | declares `pub mod embed`; `run()` delegates to `run_with()`, which takes the arguments and config for `run_cli`; the update notice after login skips embedded runs; `logout` holds `embed`'s lock from reading the session to deleting it, so no token refresh saves one meanwhile |
| `src/auth.rs` | device-code login split with a prompt callback; response fields and progress sink crate-visible for the embedding adapter; a session refresh's unavailable issuer raises `embed`'s typed error around upstream's |
| `src/config.rs` | config dir honors the embedder's override |
| `src/session.rs` | keyring service honors the embedder's override |
| `src/platform/dpop/secure_enclave.rs` | two label overrides; namespace construction lives in `embed` |
| `src/graphql.rs` | HTTP errors raise `embed`'s typed ones, each with upstream's message: a 429 with the `Retry-After` seconds, any other with its status; a read the backend failed keeps the response's `errors`, as upstream's other GraphQL errors do; a response body decodes for `embed` as a call's does |

`AGENTS.md` holds the rule that keeps it that way.

## Versioning

The version of `scalable-embed` encodes the upstream release it is built on in
its second component: `0.MAJOR_MINOR_PATCH.x`, with upstream's minor and patch
padded to two digits. Upstream `v1.4.0` maps to `0.10400.x`, and `v1.12.3` would
map to `0.11203.x`.

The last component is the fork's own patch version, not upstream's. It counts
the fork's releases on the same upstream release and restarts at 0 with the next
one.

## Syncing with upstream

`main` is upstream's releases plus the fork's commits. Upstream publishes one
squashed commit per release, tagged `vX.Y.Z`; each sync merges that tag into
`main`. Merging rather than rebasing keeps fork commits stable for anyone who
depends on them.

```bash
git fetch upstream --tags
git merge --no-commit --no-ff vX.Y.Z
# Resolve conflicts and adapt the fork to the release
# Set the version in embed/Cargo.toml to 0.<XYYZZ>.0, see "Versioning"
cargo fmt && cargo test --locked
(cd embed && cargo fmt && cargo test)
git commit
```
