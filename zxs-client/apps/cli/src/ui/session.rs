use serde::Deserialize;
use serde_json::json;

use super::{Reply, header, http_error, json_input, json_response, read_header};
use std::sync::Mutex;
use tiny_http::Request;
use zxs_core::{Result, invalid, random_hex};

pub struct Access {
    entrance: Mutex<Option<String>>,
    cookie: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    token: String,
}

impl Access {
    pub fn new(port: u16) -> Result<(Self, String)> {
        let token = random_hex::<32>()?;
        Ok((
            Self {
                entrance: Mutex::new(Some(token.clone())),
                cookie: format!("zxs_{port}={}", random_hex::<32>()?),
            },
            token,
        ))
    }

    pub fn authorize(&self, request: &mut Request) -> Result<Reply> {
        let key: Key = json_input(request, super::METADATA_LIMIT)?;
        let mut entrance = self
            .entrance
            .lock()
            .map_err(|error| invalid(error.to_string()))?;
        if entrance.as_deref() != Some(&key.token) {
            return Err(http_error(401, "access URL is invalid or already used"));
        }
        *entrance = None;
        let set_cookie = format!("{}; Path=/; HttpOnly; SameSite=Strict", self.cookie);
        Ok(json_response(&json!({ "ok": true })).with_header(header("Set-Cookie", &set_cookie)?))
    }

    pub fn valid(&self, request: &Request) -> bool {
        read_header(request, "cookie")
            .is_some_and(|header| header.split(';').any(|pair| pair.trim() == self.cookie))
    }
}
