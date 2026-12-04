use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerMeta {
    #[serde(rename = "container_id")]
    pub id: String,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VersionMeta {
    #[serde(rename = "version")]
    pub number: u32,
    pub created_at: u64,
    pub name_at_commit: String,
    pub size: u64,
    pub blake3: String,
}

#[cfg(target_os = "linux")]
pub fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
