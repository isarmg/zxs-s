use std::{
    io,
    sync::{Arc, MutexGuard, atomic::Ordering::Relaxed, mpsc},
    thread,
    time::Duration,
};

use serde_json::json;
use ureq::http::Request;

use super::{
    Body, Builder, Error, Method, Remote, Response, Result, Session, SessionToken, checked, decode,
    invalid, remote_error, response_failure,
};

type Observer = Arc<dyn Fn() -> Result<()> + Send + Sync>;

#[derive(Default)]
pub(super) struct Credentials {
    pub token: Option<SessionToken>,
    password: Option<String>,
    observer: Option<Observer>,
}

impl Remote {
    fn credentials(&self) -> Result<MutexGuard<'_, Credentials>> {
        self.auth.lock().map_err(|_| invalid("session unavailable"))
    }

    /// # Errors
    /// Returns an error if the in-memory session cannot be updated.
    pub fn use_password(&self, password: String) -> Result<()> {
        self.credentials()?.password = Some(password);
        Ok(())
    }

    /// Establishes an authenticated session using the configured password.
    ///
    /// # Errors
    /// Returns an error if the server cannot be reached or rejects the password.
    pub fn authenticate(&self) -> Result<()> {
        self.current_token(None).map(|_| ())
    }

    pub(crate) fn on_password_rejected(&self, notify: Observer) -> Result<()> {
        self.credentials()?.observer = Some(notify);
        Ok(())
    }

    #[must_use]
    pub fn needs_credentials(&self) -> bool {
        self.auth
            .try_lock()
            .is_ok_and(|auth| auth.password.is_none() && auth.token.is_none())
    }

    /// # Errors
    /// Returns an error if authentication or the session response fails.
    pub fn login(&self, password: &str) -> Result<Session> {
        let response = self
            .agent
            .post(format!("{}/sessions", self.endpoint))
            .header("content-type", "application/json")
            .send(serde_json::to_vec(&json!({"password": password}))?)?;
        if response.status().as_u16() == 401 {
            return Err(Error::PasswordRejected(response_failure(response).1));
        }
        decode(checked(response)?)
    }

    /// Revokes the session and shuts down this client's connections.
    /// Pending login callers stop waiting even if a socket read is still unwinding.
    /// # Errors
    /// Returns an error if the server cannot confirm session revocation.
    pub fn logout(&self) -> Result<()> {
        self.agent.clone().shutdown();
        self.closed.store(true, Relaxed);
        let token = std::mem::take(&mut *self.credentials()?).token;
        token
            .as_ref()
            .map_or(Ok(()), |token| self.revoke_session(token))
    }

    fn revoke_session(&self, token: &SessionToken) -> Result<()> {
        let response = ureq::Agent::new_with_config(self.agent.config().clone())
            .delete(format!("{}/sessions/current", self.endpoint))
            .header("authorization", format!("Bearer {token}"))
            .config()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .call()?;
        match response.status().as_u16() {
            200..=299 | 401 => Ok(()),
            _ => Err(remote_error(response)),
        }
    }

    fn wait_for_login(&self, password: &str) -> Result<Session> {
        // A successful handoff makes the caller responsible for revoking the token.
        let (send, receive) = mpsc::sync_channel(0);
        let remote = self.clone();
        let password = password.to_owned();
        thread::Builder::new().spawn(move || {
            if let Err(mpsc::SendError(Ok(session))) = send.send(remote.login(&password)) {
                let _ = remote.revoke_session(&session.token);
            }
        })?;
        // This interval checks cancellation; it sets no timeout on the login.
        loop {
            match receive.recv_timeout(Duration::from_millis(50)) {
                Err(mpsc::RecvTimeoutError::Timeout) if !self.closed.load(Relaxed) => (),
                result => {
                    return result.map_err(|_| io::Error::from(io::ErrorKind::NotConnected))?;
                }
            }
        }
    }

    pub(super) fn current_token(&self, rejected: Option<&SessionToken>) -> Result<SessionToken> {
        let mut auth = self.credentials()?;
        if self.closed.load(Relaxed) {
            return Err(io::Error::from(io::ErrorKind::NotConnected).into());
        }
        if let Some(current) = &auth.token
            && Some(current) != rejected
        {
            return Ok(current.clone());
        }
        let password = auth.password.as_deref().ok_or_else(|| Error::Remote {
            status: 401,
            message: "请登录服务器".into(),
        })?;
        match self.wait_for_login(password) {
            Ok(session) => {
                auth.token = Some(session.token.clone());
                Ok(session.token)
            }
            Err(error @ Error::PasswordRejected(_)) => {
                auth.token = None;
                auth.password = None;
                if let Some(observer) = &auth.observer {
                    observer()?;
                }
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn authorized(
        &self,
        method: Method,
        path: &str,
        mut send: impl FnMut(Builder) -> Result<Response<Body>>,
    ) -> Result<Response<Body>> {
        let token = self.current_token(None)?;
        let mut send_with = |method, token: &SessionToken| {
            send(
                Request::builder()
                    .method(method)
                    .uri(format!("{}{path}", self.endpoint))
                    .header("authorization", format!("Bearer {token}")),
            )
        };
        let response = send_with(method.clone(), &token)?;
        if response.status().as_u16() != 401 {
            return Ok(response);
        }
        drop(response);
        send_with(method, &self.current_token(Some(&token))?)
    }
}
