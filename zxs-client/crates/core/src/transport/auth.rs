use std::{
    io::ErrorKind::NotConnected,
    sync::{Arc, MutexGuard, atomic::Ordering::Relaxed, mpsc},
    thread,
    time::Duration,
};

use serde_json::json;
use ureq::http::Request;

use super::{
    Body, Builder, Error, Method, Remote, Response, Result, Session, SessionToken, checked, decode,
    invalid, remote_error,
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
        let response = checked(response).map_err(|error| match error {
            Error::Remote {
                status: 401,
                message,
            } => Error::PasswordRejected(message),
            error => error,
        })?;
        decode(response)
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
                result => return result.map_err(|_| ureq::Error::Io(NotConnected.into()))?,
            }
        }
    }

    pub(super) fn current_token(&self, rejected: Option<&SessionToken>) -> Result<SessionToken> {
        let mut auth = self.credentials()?;
        if self.closed.load(Relaxed) {
            return Err(ureq::Error::Io(NotConnected.into()).into());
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

#[cfg(test)]
mod tests {
    use std::{
        io::{self, BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        time::Instant,
    };

    use super::*;

    fn disconnected(error: &Error) -> bool {
        matches!(error, Error::Http(error)
            if matches!(error.as_ref(), ureq::Error::Io(error) if error.kind() == NotConnected))
    }

    fn request(listener: &TcpListener) -> io::Result<(TcpStream, String)> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let (socket, _) = loop {
            match listener.accept() {
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                result => break result?,
            }
        };
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        socket.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut reader = BufReader::new(&socket);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let size = head.lines().find_map(|line| {
            let (name, value) = line.split_once(": ")?;
            if name.eq_ignore_ascii_case("content-length") {
                value.parse().ok()
            } else {
                None
            }
        });
        io::copy(&mut reader.take(size.unwrap_or(0)), &mut io::sink())?;
        Ok((socket, head))
    }

    #[test]
    fn cancelled_login_worker_revokes_a_late_observed_session() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let remote = Remote::connect(&format!("http://{}", listener.local_addr()?))?;
        remote.use_password("fixture-password".into())?;
        let token = "b".repeat(64);
        thread::scope(|scope| {
            let remote = &remote;
            let (done, finished) = mpsc::channel();
            scope.spawn(move || done.send(remote.authenticate()));
            let (mut login, head) = request(&listener)?;
            assert!(head.starts_with("POST /sessions HTTP/1.1\r\n"));

            // Isolate application cancellation from whether socket shutdown wakes a read.
            remote.closed.store(true, Relaxed);
            assert!(matches!(
                finished.recv_timeout(Duration::from_secs(2)),
                Ok(Err(error)) if disconnected(&error)
            ));
            let body = format!(r#"{{"token":"{token}"}}"#);
            write!(
                login,
                "HTTP/1.1 201 Created\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
            let (mut revoke, head) = request(&listener)?;
            assert!(head.starts_with("DELETE /sessions/current HTTP/1.1\r\n"));
            assert!(
                head.lines()
                    .filter_map(|line| line.split_once(": "))
                    .any(|(name, value)| {
                        name.eq_ignore_ascii_case("authorization")
                            && value.strip_prefix("Bearer ") == Some(token.as_str())
                    })
            );
            revoke.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
            assert!(remote.credentials()?.token.is_none());
            assert!(matches!(
                remote.authenticate(),
                Err(error) if disconnected(&error)
            ));
            remote.logout()
        })
    }
}
