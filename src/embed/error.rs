use std::fmt;
use std::time::Duration;

use serde_json::Value;

/// An error from [`Client`](super::Client), classified like the errors
/// `sc --json` reports, so callers can match on its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    code: &'static str,
    message: String,
    retry_after: Option<Duration>,
    http_status: Option<u16>,
    graphql_errors: Vec<GraphqlError>,
    /// Whether it failed in a way time can fix that its code doesn't show:
    /// the connection broke or timed out after the response began, or the
    /// login issuer was unavailable for a session refresh.
    transient: bool,
    /// What a failed connection came down to, from its error chain.
    network_cause: Option<String>,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after: None,
            http_status: None,
            graphql_errors: Vec::new(),
            transient: false,
            network_cause: None,
        }
    }

    pub(crate) fn invalid_input(message: impl Into<String>) -> Self {
        Self::new("invalid_input", message)
    }

    /// A connection failure that can be retried, for implementations that
    /// stand in for [`Client`](super::Client). The message is display text,
    /// not used to classify the error.
    pub fn network(message: impl Into<String>) -> Self {
        Self::new("network_error", message)
    }

    /// An HTTP 429 rate limit, for implementations that stand in for
    /// [`Client`](super::Client), with the backend's wait when it supplied
    /// one. The message is display text, not used to classify the error.
    pub fn rate_limited(message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        Self {
            retry_after,
            http_status: Some(429),
            ..Self::new("rate_limited", message)
        }
    }

    /// The code `sc --json` reports in `error.code`, such as `no_session`,
    /// `rate_limited`, `network_error` or `invalid_input`. Two codes are the
    /// fork's own: `login_cancelled` for a login stopped by its `cancel` flag,
    /// and `logout_superseded` for a logout that left another login's session.
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// What an app can do about it, so it needn't tell that from the code,
    /// the HTTP status and the GraphQL errors itself. It follows upstream's
    /// classification, which a release can change as upstream learns which
    /// errors time fixes.
    pub fn next_step(&self) -> NextStep {
        match self.code {
            _ if self.needs_login() => NextStep::Login,
            "rate_limited" => NextStep::Wait(self.retry_after),
            _ if self.transient => NextStep::Retry,
            "network_error"
            | "refresh_retryable"
            | "device_locked"
            | "backend_graphql_error"
            | "retirement_response_invalid"
            | "trade_reset_busy" => NextStep::Retry,
            // Upstream asks to establish the active operation's outcome first.
            "trade_submission_busy" => NextStep::Stop,
            "backend_http_error" if matches!(self.http_status, Some(500..=599)) => NextStep::Retry,
            _ => NextStep::Stop,
        }
    }

    /// Whether only a new login fixes it: there is no session, or it can't be
    /// refreshed anymore. The same as `next_step()` being `NextStep::Login`.
    pub fn needs_login(&self) -> bool {
        matches!(self.code, "no_session" | "refresh_relogin_required")
    }

    /// How long the backend asked to wait before trying again, when it
    /// rate-limited the request with a `Retry-After` in seconds.
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    /// The HTTP status the API's GraphQL endpoint refused a request with, such
    /// as 400, 429 for a rate limit, or 503. None for any other error, such as
    /// a network error or GraphQL errors, which come with a 200.
    pub fn http_status(&self) -> Option<u16> {
        self.http_status
    }

    /// The errors the backend answered with in a GraphQL response's `errors`,
    /// in its order, when they failed the request. Empty for any other error,
    /// such as an HTTP error.
    pub fn graphql_errors(&self) -> &[GraphqlError] {
        &self.graphql_errors
    }

    /// What a request's failed connection came down to: the innermost cause
    /// in its error chain, such as `operation timed out` or `Connection
    /// refused (os error 61)`, where the message leads with what the request
    /// was for. None unless the request couldn't be sent, or its response
    /// broke off or timed out.
    pub fn network_cause(&self) -> Option<&str> {
        self.network_cause.as_deref()
    }
}

/// What an app can do about an [`Error`], from [`Error::next_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextStep {
    /// Log in again: there is no session, or it can't be refreshed anymore.
    Login,
    /// Wait, then try again: the backend rate-limited the request. Holds how
    /// long its `Retry-After` asked to wait; without one, wait generously.
    Wait(Option<Duration>),
    /// Try again later: the network or the backend failed (a network error,
    /// a response cut off or timed out, a 5xx, a read it answered with an
    /// `INTERNAL_SERVER_ERROR`, `backend_graphql_error`, or a retirement
    /// overview in a shape upstream doesn't expect), the login issuer was
    /// unavailable, the Mac is locked, a session refresh needs repeating, or
    /// another trade operation was active as `broker trade reset` ran.
    /// A command that changes the account may have gone through before the
    /// network or the backend failed, so check its outcome before repeating it.
    Retry,
    /// Don't repeat it as it is: it fails the same way until the request, the
    /// account or the app's config changes. Such as a 4xx, other GraphQL
    /// errors, invalid input, `data` that doesn't fit your type, a trade
    /// control, or a cancelled login. Also when a session refresh found the
    /// session replaced by another login with another identity or mode
    /// (`session_changed`): repeated, the call would run with that session.
    /// When a logout left the session that another login saved meanwhile
    /// (`logout_superseded`): repeated, it would end that login.
    /// And when another trade operation was active as a trade was confirmed
    /// (`trade_submission_busy`): find out how it ended before confirming
    /// again.
    Stop,
}

/// One error from a GraphQL response's `errors`, as the backend sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphqlError(Value);

impl GraphqlError {
    /// Its `message`, such as `Transaction with ID … not found`.
    pub fn message(&self) -> Option<&str> {
        self.0["message"].as_str()
    }

    /// Its `extensions.code`, such as `BAD_REQUEST` or `UNAUTHENTICATED`.
    pub fn code(&self) -> Option<&str> {
        self.0["extensions"]["code"].as_str()
    }

    /// Its `validationErrors.errorCode`, such as `TransactionNotFound`, also
    /// when under `extensions` or in a list, as upstream reads it.
    pub fn validation_error_code(&self) -> Option<&str> {
        fn error_code(value: &Value) -> Option<&str> {
            match value {
                Value::Array(items) => items.iter().find_map(|item| item["errorCode"].as_str()),
                value => value["errorCode"].as_str(),
            }
        }
        error_code(&self.0["validationErrors"])
            .or_else(|| error_code(&self.0["extensions"]["validationErrors"]))
    }

    /// Its `path` as the backend sent it, if a list. GraphQL means it to name
    /// the field that failed, but errors from Scalable's broker queries have
    /// come without one, or with an error message in it instead.
    pub fn path(&self) -> Option<&[Value]> {
        self.0["path"].as_array().map(Vec::as_slice)
    }

    /// The whole error object, for fields the accessors don't cover.
    pub fn json(&self) -> &Value {
        &self.0
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<anyhow::Error> for Error {
    fn from(err: anyhow::Error) -> Self {
        let retry_after = (err.chain())
            .find_map(|cause| cause.downcast_ref::<RateLimited>())
            .and_then(|limited| limited.retry_after);
        let http_status = err.chain().find_map(|cause| {
            (cause.downcast_ref::<HttpError>().map(|http| http.status))
                .or_else(|| cause.downcast_ref::<RateLimited>().map(|_| 429))
        });
        let graphql_errors = response_errors(&err);
        let network_cause = (err.chain())
            .any(|cause| {
                cause
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(broke_off)
            })
            .then(|| err.root_cause().to_string());
        // Upstream classifies a response that breaks off as it reads the body
        // as `internal_error`, as it does data that doesn't parse.
        let transient =
            network_cause.is_some() || err.chain().any(|cause| cause.is::<IssuerUnavailable>());
        Self {
            retry_after,
            http_status,
            graphql_errors,
            transient,
            network_cause,
            ..Self::new(
                crate::machine::classify_error(&err).code,
                crate::machine::user_error_message(&err),
            )
        }
    }
}

/// The errors of the GraphQL response that failed `err`, from the error
/// upstream raises it with: one it refused, or a read the backend failed.
fn response_errors(err: &anyhow::Error) -> Vec<GraphqlError> {
    use crate::graphql::{GraphqlApplicationError, GraphqlReadServerError};
    let errors = err.chain().find_map(|cause| {
        if let Some(refused) = cause.downcast_ref::<GraphqlApplicationError>() {
            return Some(&refused.errors);
        }
        (cause.downcast_ref::<GraphqlReadServerError>()).map(|failed| &failed.1)
    });
    match errors {
        Some(Value::Array(items)) => items.iter().cloned().map(GraphqlError).collect(),
        Some(other) => vec![GraphqlError(other.clone())],
        None => Vec::new(),
    }
}

/// Whether a request failed for its connection: it couldn't be sent, or the
/// response broke off or timed out. A body that arrived but doesn't parse is
/// a decode error too, of a JSON error.
fn broke_off(err: &reqwest::Error) -> bool {
    use std::error::Error as _;
    err.is_timeout()
        || err.is_connect()
        || err.is_request()
        || err.is_body()
        || (err.is_decode()
            && !err
                .source()
                .is_some_and(|source| source.is::<serde_json::Error>()))
}

/// A rate limit, which `graphql.rs` raises with the backend's `Retry-After`
/// beside its message, so `Error::retry_after` needn't read it back out of
/// the text. Its message is upstream's, which upstream classifies by.
#[derive(Debug)]
pub(crate) struct RateLimited {
    message: String,
    retry_after: Option<Duration>,
}

/// The hook `graphql.rs` raises a 429 with: upstream's `message`, and the
/// `Retry-After` seconds it read from the response, if a number.
pub(crate) fn rate_limited(message: String, retry_after_seconds: Option<u64>) -> RateLimited {
    RateLimited {
        message,
        retry_after: retry_after_seconds.map(Duration::from_secs),
    }
}

impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RateLimited {}

/// An HTTP error other than a 429, which `graphql.rs` raises with the status
/// beside its message, so `Error::http_status` needn't read it back out of the
/// text. Its message is upstream's, which upstream classifies by.
#[derive(Debug)]
pub(crate) struct HttpError {
    message: String,
    status: u16,
}

/// The hook `graphql.rs` raises an HTTP error other than a 429 with:
/// upstream's `message`, and the response's `status`.
pub(crate) fn http_error(message: String, status: u16) -> HttpError {
    HttpError { message, status }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpError {}

/// The login issuer's metadata or signing keys being unavailable as a session
/// refresh starts, which `auth.rs` raises around upstream's error, so the
/// refresh's error can say to try again. Upstream classifies it as
/// `internal_error`, by its message.
#[derive(Debug)]
pub(crate) struct IssuerUnavailable(anyhow::Error);

/// The hook `auth.rs` raises an unavailable issuer with, around upstream's
/// `error`. The error chain reads as `error`'s did: upstream builds these
/// errors from messages, so no typed error it classifies by goes missing.
pub(crate) fn issuer_unavailable(error: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(IssuerUnavailable(error))
}

impl fmt::Display for IssuerUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Its own message only, as the chain continues with its sources.
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for IssuerUnavailable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl From<clap::Error> for Error {
    fn from(err: clap::Error) -> Self {
        Self::invalid_input(err.to_string().trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_the_wait_a_rate_limit_asked_for() {
        let message =
            "RATE_LIMITED: backend rate limit exceeded during BrokerOverview; retry after 30s";
        let limited = |seconds| {
            let err = anyhow::Error::new(rate_limited(message.to_string(), seconds));
            Error::from(err.context("query failed"))
        };
        let err = limited(Some(30));
        // Classified and worded as upstream's message alone was.
        let plain = Error::from(anyhow::anyhow!(message).context("query failed"));
        assert_eq!(err.code(), "rate_limited");
        assert_eq!(
            (err.code(), err.to_string()),
            (plain.code(), plain.to_string())
        );
        assert_eq!(err.retry_after(), Some(Duration::from_secs(30)));
        assert_eq!(limited(None).retry_after(), None);
        // A wait in another error's text is none.
        let err = Error::from(anyhow::anyhow!("GraphQL HTTP error 400: retry after 30s"));
        assert_eq!(err.retry_after(), None);
    }

    #[test]
    fn carries_the_status_of_an_http_error() {
        let message = "GraphQL HTTP error 400 during TransactionDetails";
        let err = anyhow::Error::new(http_error(message.to_string(), 400));
        let err = Error::from(err.context("query failed"));
        // Classified and worded as upstream's message alone was.
        let plain = Error::from(anyhow::anyhow!(message).context("query failed"));
        assert_eq!(err.code(), "backend_http_error");
        assert_eq!(
            (err.code(), err.to_string()),
            (plain.code(), plain.to_string())
        );
        assert_eq!(err.http_status(), Some(400));
        // A status in another error's text is none.
        assert_eq!(plain.http_status(), None);

        let limited = anyhow::Error::new(rate_limited("RATE_LIMITED".to_string(), None));
        assert_eq!(Error::from(limited).http_status(), Some(429));
        let refused = refused(serde_json::json!([]));
        assert_eq!(Error::from(refused).http_status(), None);
    }

    /// The error a query fails with when the backend answers it with `errors`,
    /// as `graphql.rs` decodes the response.
    fn refused(errors: Value) -> anyhow::Error {
        let body = serde_json::json!({"errors": errors}).to_string();
        let query = "query TransactionDetails { transaction { id } }";
        crate::graphql::decode_graphql_body(&body, Some("TransactionDetails"), query)
            .expect_err("refused")
    }

    #[test]
    fn carries_the_graphql_errors_a_response_failed_with() {
        // As the backend refuses a transaction it doesn't know, and an empty ID.
        let errors = serde_json::json!([
            {
                "errorType": "DataFetchingException",
                "extensions": {"classification": "DataFetchingException", "code": "BAD_REQUEST"},
                "message": "Transaction with ID tx-1 not found",
                "validationErrors": {"errorCode": "TransactionNotFound"}
            },
            {
                "errorType": "DataFetchingException",
                "extensions": {"classification": "DataFetchingException", "code": "BAD_REQUEST"},
                "validationErrors": {}
            }
        ]);
        let err = Error::from(refused(errors.clone()).context("query failed"));
        assert_eq!(err.code(), "internal_error");
        assert_eq!(
            err.to_string(),
            "query failed: GraphQL returned errors for TransactionDetails (code: BAD_REQUEST)"
        );

        let [found, empty] = err.graphql_errors() else {
            panic!("two errors: {:?}", err.graphql_errors());
        };
        assert_eq!(found.message(), Some("Transaction with ID tx-1 not found"));
        assert_eq!(found.code(), Some("BAD_REQUEST"));
        assert_eq!(found.validation_error_code(), Some("TransactionNotFound"));
        assert_eq!(found.json()["errorType"], "DataFetchingException");
        assert_eq!(found.json(), &errors[0]);
        assert_eq!(
            (empty.message(), empty.code(), empty.validation_error_code()),
            (None, Some("BAD_REQUEST"), None)
        );
        assert_eq!((found.path(), empty.path()), (None, None));
        // A path in GraphQL's shape, as upstream's order code reads one.
        let at_order = Error::from(refused(serde_json::json!([{"path": ["placeOrder"]}])));
        let placed = serde_json::json!("placeOrder");
        assert_eq!(at_order.graphql_errors()[0].path(), Some(&[placed][..]));
        let plain = anyhow::anyhow!("GraphQL returned errors for TransactionDetails");
        assert!(Error::from(plain).graphql_errors().is_empty());

        // A read the backend failed, which upstream raises as another error.
        let errors = serde_json::json!([
            {"message": "Internal Server Error", "extensions": {"code": "INTERNAL_SERVER_ERROR"}}
        ]);
        let err = Error::from(refused(errors.clone()));
        assert_eq!(err.code(), "backend_graphql_error");
        let [failed] = err.graphql_errors() else {
            panic!("one error: {:?}", err.graphql_errors());
        };
        assert_eq!(failed.json(), &errors[0]);
    }

    #[test]
    fn reads_validation_error_codes_where_upstream_does() {
        let code = |error| {
            let err = Error::from(refused(error));
            (err.graphql_errors().iter())
                .map(|error| error.validation_error_code().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let under_extensions = serde_json::json!(
            [{"extensions": {"validationErrors": {"errorCode": "PortfolioGroupNotFound"}}}]
        );
        assert_eq!(
            code(under_extensions),
            [Some("PortfolioGroupNotFound".into())]
        );
        let listed = serde_json::json!(
            [{"validationErrors": [{"field": "name"}, {"errorCode": "GroupAlreadyExists"}]}]
        );
        assert_eq!(code(listed), [Some("GroupAlreadyExists".into())]);
        // Not a list, against the spec: kept as the one error it is.
        let single = serde_json::json!({"validationErrors": {"errorCode": "TransactionNotFound"}});
        assert_eq!(code(single), [Some("TransactionNotFound".into())]);
    }

    #[test]
    fn preserves_refresh_relogin_required_from_the_error_chain() {
        let source = crate::auth::refresh_relogin_required("refresh token was rejected")
            .into_error()
            .context("query failed");
        let err = Error::from(source);
        assert_eq!(err.code(), "refresh_relogin_required");
        assert!(err.needs_login());
    }

    #[test]
    fn constructs_retryable_errors_without_classifying_their_messages() {
        let offline = Error::network("connection unavailable");
        assert_eq!(offline.code(), "network_error");
        assert_eq!(offline.next_step(), NextStep::Retry);
        assert_eq!(offline.to_string(), "connection unavailable");
        assert_eq!(offline.http_status(), None);
        assert_eq!(offline.retry_after(), None);
        assert!(offline.graphql_errors().is_empty());

        for wait in [None, Some(Duration::from_secs(120))] {
            let limited = Error::rate_limited("please slow down", wait);
            assert_eq!(limited.code(), "rate_limited");
            assert_eq!(limited.next_step(), NextStep::Wait(wait));
            assert_eq!(limited.to_string(), "please slow down");
            assert_eq!(limited.http_status(), Some(429));
            assert_eq!(limited.retry_after(), wait);
            assert!(limited.graphql_errors().is_empty());
        }
    }

    #[test]
    fn tells_what_to_do_next_about_each_error_as_upstream_raises_it() {
        let next = |err: anyhow::Error| Error::from(err.context("query failed")).next_step();
        let http = |status| {
            let message = format!("GraphQL HTTP error {status} during BrokerPortfolio");
            anyhow::Error::new(http_error(message, status))
        };
        let limited = |seconds| {
            let message = "RATE_LIMITED: backend rate limit exceeded".to_string();
            anyhow::Error::new(rate_limited(message, seconds))
        };

        let no_session = anyhow::anyhow!("no session file").context("No active session.");
        assert_eq!(next(no_session), NextStep::Login);
        let rejected = crate::auth::refresh_relogin_required("refresh token was rejected");
        assert_eq!(next(rejected.into_error()), NextStep::Login);

        let wait = Duration::from_secs(30);
        assert_eq!(next(limited(Some(30))), NextStep::Wait(Some(wait)));
        assert_eq!(next(limited(None)), NextStep::Wait(None));

        let offline = anyhow::anyhow!("dns error").context("Failed to call GraphQL endpoint");
        assert_eq!(next(offline), NextStep::Retry);
        assert_eq!(next(http(503)), NextStep::Retry);
        let locked =
            crate::platform::dpop::map_secure_enclave_signing_error(-25308, "OSStatus -25308");
        assert_eq!(next(locked), NextStep::Retry);
        let unsaved = anyhow::anyhow!("disk full");
        let unsaved = crate::auth::refresh_retryable_with_error("session not saved", unsaved);
        assert_eq!(next(unsaved.into_error()), NextStep::Retry);

        assert_eq!(next(http(400)), NextStep::Stop);
        let errors = serde_json::json!([{"message": "Transaction with ID tx-1 not found"}]);
        assert_eq!(next(refused(errors)), NextStep::Stop);
        let errors = serde_json::json!([{"extensions": {"code": "INTERNAL_SERVER_ERROR"}}]);
        assert_eq!(next(refused(errors)), NextStep::Retry);
        let mutation = Error::invalid_input("query: mutations aren't allowed");
        assert_eq!(mutation.next_step(), NextStep::Stop);
        let cancelled = Error::new("login_cancelled", "login cancelled");
        assert_eq!(cancelled.next_step(), NextStep::Stop);
        let changed = anyhow::Error::new(crate::session::SessionChanged);
        assert_eq!(next(changed), NextStep::Stop);

        // Upstream's diagnostics, by the code and exit code it raises them with.
        let diagnostic = |code| {
            let diagnostic = crate::diagnostic::Diagnostic::new(code, 30, code, Vec::new());
            anyhow::Error::new(diagnostic)
        };
        assert_eq!(next(diagnostic("trade_reset_busy")), NextStep::Retry);
        let invalid = diagnostic("retirement_response_invalid");
        assert_eq!(next(invalid), NextStep::Retry);
        assert_eq!(next(diagnostic("trade_submission_busy")), NextStep::Stop);
        let unclear = diagnostic("trade_reconciliation_required");
        assert_eq!(next(unclear), NextStep::Stop);
    }

    /// The error reading a GraphQL response's body fails with, as `graphql.rs`
    /// reads it, when the server sends `response` and then closes the
    /// connection, or with `stall`, keeps it open until the client gives up.
    fn read_body(response: String, stall: bool) -> Error {
        use anyhow::Context;
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let url = format!("http://{}/graphql", listener.local_addr().expect("address"));
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("connection");
            let mut buffer = [0; 4096];
            let _ = stream.read(&mut buffer);
            stream.write_all(response.as_bytes()).expect("response");
            if stall {
                // Until the client hangs up, or a bug would hang the test.
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .expect("read timeout");
                while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
            }
        });
        // Long enough for the response's head to arrive on a busy machine.
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("client");
        let response = client.post(url).send().expect("the response's head");
        let err = (response.json::<Value>())
            .context("Failed to parse GraphQL JSON response")
            .expect_err("an unreadable body");
        server.join().expect("server");
        Error::from(err.context("query failed"))
    }

    #[test]
    fn retries_a_response_that_breaks_off_but_not_one_that_does_not_parse() {
        let head = |length| format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n");
        let cut_off = read_body(head(100) + r#"{"data":"#, false);
        let timed_out = read_body(head(100) + r#"{"data":"#, true);
        for err in [cut_off, timed_out] {
            // Classified as upstream classifies it.
            assert_eq!(err.code(), "internal_error");
            assert_eq!(err.next_step(), NextStep::Retry, "{err}");
            let cause = err.network_cause().expect("a network cause");
            assert!(err.to_string().ends_with(cause), "{err}");
        }
        let garbled = read_body(head(9) + "not json!", false);
        assert_eq!(
            (garbled.code(), garbled.next_step()),
            ("internal_error", NextStep::Stop)
        );
        assert_eq!(garbled.network_cause(), None);
    }

    /// The error sending a GraphQL request to `address` fails with, as
    /// `graphql.rs` sends it, given up on after `timeout`.
    fn send(address: std::net::SocketAddr, timeout: Duration) -> Error {
        use anyhow::Context;

        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .expect("client");
        let err = (client.post(format!("http://{address}/graphql")).send())
            .context("Failed to call GraphQL endpoint")
            .expect_err("no response");
        Error::from(err.context("query failed"))
    }

    #[test]
    fn says_what_a_failed_connection_came_down_to() {
        // A server that takes the request and never answers.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("connection");
            std::thread::sleep(Duration::from_secs(1));
            drop(stream);
        });
        let timed_out = send(address, Duration::from_millis(200));
        server.join().expect("server");
        assert_eq!(timed_out.code(), "network_error");
        assert_eq!(timed_out.network_cause(), Some("operation timed out"));

        // Nobody listening, which the OS words.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let refused = send(address, Duration::from_secs(2));
        let cause = refused.network_cause().expect("a network cause");
        assert!(cause.starts_with("Connection refused"), "{cause}");
        assert!(refused.to_string().ends_with(cause), "{refused}");

        // Errors that aren't a connection's have none.
        let message = "GraphQL HTTP error 503 during BrokerPortfolio".to_string();
        assert_eq!(
            Error::from(anyhow::Error::new(http_error(message, 503))).network_cause(),
            None
        );
        assert_eq!(Error::network("offline").network_cause(), None);
    }

    #[test]
    fn retries_a_refresh_the_login_issuer_is_unavailable_for() {
        let unavailable = || {
            anyhow::anyhow!("OIDC discovery request returned HTTP 503 at https://issuer.example")
                .context("Failed fetching OIDC discovery")
        };
        let err = Error::from(issuer_unavailable(unavailable()).context("query failed"));
        // Classified and worded as upstream's error alone was.
        let plain = Error::from(unavailable().context("query failed"));
        assert_eq!(plain.next_step(), NextStep::Stop);
        assert_eq!(
            (err.code(), err.to_string()),
            (plain.code(), plain.to_string())
        );
        assert_eq!(err.next_step(), NextStep::Retry);
    }
}
