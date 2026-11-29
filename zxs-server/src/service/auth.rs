#[cfg(test)]
mod tests;

use std::sync::Arc;

use super::{Error, Result, SessionToken, State, hex, random};
use crate::domain::Session;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use zeroize::Zeroizing;

pub fn password_hash(password: &str) -> Result<String> {
    let salt = SaltString::encode_b64(&random::<16>()?).map_err(config_error)?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(config_error)?
        .to_string())
}

fn config_error(error: impl std::fmt::Display) -> Error {
    Error::Config(error.to_string())
}

impl State {
    pub async fn login(self: Arc<Self>, password: Zeroizing<String>) -> Result<Session> {
        let guard = Arc::clone(&self.password_check).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            self.create_session(&password)
        })
        .await?
    }

    fn create_session(&self, password: &str) -> Result<Session> {
        self.healthy()?;
        let stored = PasswordHash::new(&self.config.password_hash).map_err(config_error)?;
        Argon2::default()
            .verify_password(password.as_bytes(), &stored)
            .map_err(|_| Error::Unauthorized)?;
        let token = SessionToken::parse(hex(random::<32>()?))?;
        self.sessions
            .lock()
            .map_err(|_| Error::Recovery)?
            .insert(blake3::hash(token.as_str().as_bytes()));
        Ok(Session { token })
    }

    pub fn logout(&self, token: &SessionToken) -> Result<()> {
        self.check_session(token, true)
    }

    pub fn authorize(&self, token: &SessionToken) -> Result<()> {
        self.check_session(token, false)
    }

    fn check_session(&self, token: &SessionToken, revoke: bool) -> Result<()> {
        self.healthy()?;
        let digest = blake3::hash(token.as_str().as_bytes());
        let mut sessions = self.sessions.lock().map_err(|_| Error::Recovery)?;
        let active = if revoke {
            sessions.remove(&digest)
        } else {
            sessions.contains(&digest)
        };
        active.then_some(()).ok_or(Error::Unauthorized)
    }
}
