use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error as _},
};

use super::{Container, ContainerId, FileName, FolderPath, RecycleId, Recycled, Result};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerCursor {
    pub folder: FolderPath,
    pub name: FileName,
    pub id: ContainerId,
}

impl ContainerCursor {
    pub fn encode(container: &Container) -> Result<String> {
        encode(&Self {
            folder: container.folder.clone(),
            name: container.name.clone(),
            id: container.id.clone(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecycleCursor {
    pub at: u64,
    pub id: RecycleId,
}

impl RecycleCursor {
    pub fn encode(entry: &Recycled) -> Result<String> {
        encode(&Self {
            at: entry.recycle.recycled_at,
            id: entry.recycle.recycle_id.clone(),
        })
    }
}

pub fn decode<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    input: D,
) -> std::result::Result<Option<T>, D::Error> {
    let Some(value) = Option::<String>::deserialize(input)? else {
        return Ok(None);
    };
    let invalid = || D::Error::custom("invalid cursor");
    if value.len() > 8192 {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(value).map_err(|_| invalid())?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| D::Error::custom(super::Error::Json(error)))
}

fn encode(value: &impl Serialize) -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(value)?))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Result, encode};
    use crate::domain::{Filter, RecycleFilter};

    #[test]
    fn filters_keep_optional_cursors_and_strict_record_shapes() -> Result<()> {
        let id = "2026040900112233445566778899aabb";
        let live = encode(&json!({
            "folder": "/disk/notes",
            "name": "list.txt",
            "id": id,
        }))?;
        let list: Filter = serde_json::from_value(json!({"cursor": live, "limit": 7}))?;
        assert_eq!(list.limit, Some(7));
        assert!(!list.recursive);
        let cursor = list
            .cursor
            .ok_or_else(|| crate::domain::invalid("missing cursor"))?;
        assert_eq!(cursor.folder.as_str(), "/disk/notes");
        assert_eq!(cursor.name.as_str(), "list.txt");
        assert_eq!(cursor.id.as_str(), id);

        let recycle = encode(&json!({"at": 12345, "id": id}))?;
        let page: RecycleFilter = serde_json::from_value(json!({"cursor": recycle}))?;
        let cursor = page
            .cursor
            .ok_or_else(|| crate::domain::invalid("missing cursor"))?;
        assert_eq!(cursor.at, 12345);
        assert_eq!(cursor.id.as_str(), id);

        let absent: Filter = serde_json::from_value(json!({}))?;
        let empty: RecycleFilter = serde_json::from_value(json!({"cursor": null}))?;
        assert!(absent.cursor.is_none() && empty.cursor.is_none());
        assert!(serde_json::from_value::<RecycleFilter>(json!({"cursor": live})).is_err());
        let unknown = encode(&json!({"at": 12345, "id": id, "note": "extra"}))?;
        let error = serde_json::from_value::<RecycleFilter>(json!({"cursor": unknown}))
            .err()
            .ok_or_else(|| crate::domain::invalid("unexpectedly read an unknown field"))?;
        assert!(error.to_string().contains("JSON: unknown field"));
        Ok(())
    }
}
