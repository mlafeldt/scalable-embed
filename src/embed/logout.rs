//! What makes `sc logout` leave no session behind.

use serde_json::Value;

use super::{Error, Result};
use crate::cli::Commands;
use crate::config::AppConfig;
use crate::session::{SessionManager, SessionRefreshLock};

/// The hook `sc logout` holds from reading the session to deleting it, so no
/// token refresh saves a session meanwhile, which the deletion would spare.
/// Taken after logout's cleanup, which takes the trade state lock: upstream
/// takes that one first, and a trade refreshes its session while holding it.
pub(crate) fn lock() -> anyhow::Result<SessionRefreshLock> {
    SessionRefreshLock::acquire()
}

/// Runs `logout`, a parsed `sc logout`, and returns its `data`. Fails with
/// code `logout_superseded` if a session is left: another login's.
pub(super) fn run(
    logout: Commands,
    config: &AppConfig,
    sessions: &mut SessionManager,
) -> Result<Value> {
    let data = crate::run_machine_command(logout, config, sessions)?;
    if sessions.load_active()?.is_some() {
        return Err(Error::new(
            "logout_superseded",
            "another login saved a session during the logout",
        ));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard, mpsc};
    use std::time::Duration;

    use mockito::{Server, ServerGuard};

    use super::*;
    use crate::broker::http_test_support::{
        EnvGuard, ensure_runtime_dpop_key, sample_config, sample_stored_session,
    };
    use crate::broker::trade::state::TradeStateLock;
    use crate::broker_context::{BrokerContext, context_file_path, save_context};
    use crate::channel::TestEnvConfigOverrideGuard;
    use crate::cli::LogoutArgs;
    use crate::config::{AuthConfig, EnvConfig};
    use crate::embed::{Client, NextStep};
    use crate::session::StoredSession;

    /// Whether a token refresh could start now. Upstream keeps the name of
    /// the lock's file to itself.
    fn refresh_lock_is_free() -> bool {
        crate::platform::state_lock::try_acquire("session-refresh.lock", "session refresh")
            .expect("lock file")
            .is_some()
    }

    /// `sc logout --json`, as `Client::run` and `Client::logout` run it.
    fn by_client(client: &mut Client) -> Result<Value> {
        client.run(["logout"])
    }

    /// `sc logout`, as `run_cli` runs it.
    fn by_cli(client: &mut Client) -> Result<Value> {
        let logout = Commands::Logout(LogoutArgs { json: false });
        crate::run_human_command(logout, &client.config, &mut client.session_manager)?;
        Ok(Value::Null)
    }

    /// A token refresh by another client, which the logout holds off until
    /// it has left no session to save over.
    fn refresh(sessions: &mut SessionManager, go_on: &dyn Fn()) {
        assert!(!refresh_lock_is_free(), "a refresh can start meanwhile");
        go_on();
        let _refresh = SessionRefreshLock::acquire().expect("refresh lock");
        let (old, new) = (stored_session("old"), stored_session("new"));
        let saved = (sessions.save_active_if_matches(&old, &new)).expect("session lookup");
        assert!(!saved, "the refresh's session outlived the logout");
    }

    /// A session with tokens to revoke. Needs the signing key in place.
    fn stored_session(token: &str) -> StoredSession {
        let mut stored = sample_stored_session(crate::channel::current_env());
        stored.session.access_token = format!("access-{token}");
        stored.session.refresh_token = Some(format!("refresh-{token}"));
        stored
    }

    /// A client logged in to the `old` session, with a backend and a config
    /// dir of the test's own.
    struct LoggedIn {
        client: Client,
        backend: ServerGuard,
        _backend: TestEnvConfigOverrideGuard,
        _config_dir_var: EnvGuard,
        _config_dir: tempfile::TempDir,
        _env: MutexGuard<'static, ()>,
    }

    impl LoggedIn {
        fn new() -> Self {
            let _env = crate::lock_test_env();
            let config_dir = tempfile::tempdir().expect("tempdir");
            let path = config_dir.path().to_string_lossy().into_owned();
            let _config_dir_var = EnvGuard::set("SC_CONFIG_DIR", path);
            let backend = Server::new();
            let _backend = TestEnvConfigOverrideGuard::set(EnvConfig {
                graphql_url: format!("{}/graphql", backend.url()),
                auth: AuthConfig {
                    issuer: backend.url(),
                    audience: "aud".to_string(),
                    client_id: "client-id".to_string(),
                },
            });
            let config = sample_config();
            ensure_runtime_dpop_key(&config);
            let mut session_manager = SessionManager::new(&config).expect("sessions");
            session_manager
                .save_active(&stored_session("old"))
                .expect("logged in");
            Self {
                client: Client {
                    config,
                    session_manager,
                },
                backend,
                _backend,
                _config_dir_var,
                _config_dir: config_dir,
                _env,
            }
        }

        /// Logs out with `logout` while another client does `other_client` to
        /// the stored session, starting once the old session's tokens are being
        /// revoked.
        /// The revocation goes on when `other_client` returns, or calls its
        /// second argument to do the rest after the logout.
        fn logout_during(
            &mut self,
            logout: fn(&mut Client) -> Result<Value>,
            other_client: impl FnOnce(&mut SessionManager, &dyn Fn()) + Send + 'static,
        ) -> Result<Value> {
            let config = self.client.config.clone();
            let (revoking, revoked) = mpsc::channel();
            let (go_on, waiting) = mpsc::channel();
            let other_client = std::thread::spawn(move || {
                revoked.recv().expect("a revocation");
                let go_on = || {
                    let _ = go_on.send(());
                };
                other_client(&mut SessionManager::new(&config).expect("sessions"), &go_on);
                go_on();
            });
            let waiting = Mutex::new(waiting);
            let revocation = (self.backend)
                .mock("POST", "/oauth/revoke")
                .with_body_from_request(move |_| {
                    revoking.send(()).expect("the other client waits");
                    // No longer, so that a mistake fails the test, not hangs it.
                    let waiting = waiting.lock().expect("one revocation");
                    let _ = waiting.recv_timeout(Duration::from_secs(10));
                    Vec::new()
                })
                .expect(1)
                .create();
            let result = logout(&mut self.client);
            revocation.assert();
            other_client.join().expect("the other client");
            result
        }

        fn session(&self) -> Option<StoredSession> {
            (self.client.session_manager.load_active()).expect("session lookup")
        }
    }

    #[test]
    fn ends_a_session_whose_tokens_another_client_is_refreshing() {
        for logout in [by_client, by_cli] {
            let mut logged_in = LoggedIn::new();
            (logged_in.logout_during(logout, refresh)).expect("logged out");
            assert_eq!(logged_in.session(), None);
        }
    }

    #[test]
    fn keeps_another_login_and_says_so() {
        let mut logged_in = LoggedIn::new();
        let kept = logged_in.logout_during(by_client, |sessions, _| {
            (sessions.save_active_locked(&stored_session("new"))).expect("login saved");
        });
        let err = kept.expect_err("still logged in");
        assert_eq!(err.code(), "logout_superseded");
        assert_eq!(err.next_step(), NextStep::Stop);
        assert_eq!(logged_in.session(), Some(stored_session("new")));
    }

    #[test]
    fn leaves_the_refresh_lock_free_while_it_waits_for_a_trade() {
        for logout in [by_client, by_cli] {
            let mut logged_in = LoggedIn::new();
            let context = BrokerContext {
                account_id: "account".to_string(),
                portfolio_id: None,
            };
            save_context(context).expect("broker context");
            let context = context_file_path().expect("broker context path");
            let trade = TradeStateLock::acquire().expect("trade state lock");
            let (waiting, free, logged_out) = std::thread::scope(|scope| {
                let logout = scope.spawn(|| logout(&mut logged_in.client));
                // The logout deletes the broker context, then waits for the trade.
                let waiting = (0..500).any(|_| {
                    std::thread::sleep(Duration::from_millis(10));
                    !context.exists()
                });
                let free = refresh_lock_is_free();
                drop(trade);
                (waiting, free, logout.join().expect("logout"))
            });
            assert!(waiting, "the logout left the broker context");
            // Or the trade and the logout would wait for each other's lock.
            assert!(free, "a trade can't refresh its session meanwhile");
            logged_out.expect("logged out");
            assert_eq!(logged_in.session(), None);
        }
    }
}
