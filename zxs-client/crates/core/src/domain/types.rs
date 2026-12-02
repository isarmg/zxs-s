use std::fmt::{Display, Formatter};
use std::num::NonZeroU32;

use crate::name_policy::{validate_component, validate_tag};
use serde::{Deserialize, Deserializer, Serialize};

use super::{Result, invalid};

macro_rules! text_type {
    ($name:ident, $validate:expr, $message:literal) => {
        text_type!($name, |value: &str| ($validate)(value)
            .then_some(())
            .ok_or_else(|| invalid($message)));
    };
    ($name:ident, $validate:expr) => {
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// # Errors
            ///
            /// Returns an error if the supplied text does not match the required format.
            pub fn parse(value: impl Into<String>) -> Result<Self> {
                let value = value.into();
                ($validate)(&value)?;
                Ok(Self(value))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::str::FromStr for $name {
            type Err = super::Error;
            fn from_str(value: &str) -> Result<Self> {
                Self::parse(value)
            }
        }

        impl Display for $name {
            fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                Self::parse(String::deserialize(d)?).map_err(serde::de::Error::custom)
            }
        }
    };
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn validate_tags<'a>(tags: impl IntoIterator<Item = &'a String>) -> Result<()> {
    tags.into_iter()
        .try_for_each(|tag| validate_tag(tag).map_err(|error| invalid(error.to_string())))
}

pub(super) fn component(value: &str) -> Result<()> {
    validate_component(value).map_err(|error| invalid(error.to_string()))
}

const MAX_PATH_BYTES: usize = 1024;

fn folder(value: &str) -> Result<()> {
    if value == "/" {
        return Ok(());
    }
    let tail = value
        .strip_prefix('/')
        .filter(|_| value.len() <= MAX_PATH_BYTES)
        .ok_or_else(|| invalid("invalid_name: invalid folder path or length"))?;
    tail.split('/').try_for_each(component)
}

text_type!(ContainerId, |v| hex(v, 32), "invalid container ID");

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum CommitTarget {
    Tracked(ContainerId),
    At {
        tracked: ContainerId,
        path: FolderPath,
    },
    SameName {
        same_name: ContainerId,
    },
}
text_type!(TxId, |v| hex(v, 32), "invalid temporary transaction ID");
text_type!(RecycleId, |v| hex(v, 32), "invalid recycle ID");
text_type!(Blake3Hash, |v| hex(v, 64), "invalid BLAKE3 hash");
text_type!(SessionToken, |v| hex(v, 64), "invalid session token");
text_type!(FolderPath, folder);
text_type!(FileName, component);
text_type!(DiskName, component);

impl FolderPath {
    /// Joins this folder with a validated child name.
    ///
    /// # Errors
    /// Returns an error if the combined path exceeds the folder path length limit.
    pub fn child(&self, name: &FileName) -> Result<Self> {
        let path = format!("{}/{name}", self.0.trim_end_matches('/'));
        if path.len() > MAX_PATH_BYTES {
            return Err(invalid("invalid_name: invalid folder path or length"));
        }
        Ok(Self(path))
    }

    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        if self.0 == "/" {
            return None;
        }
        let (parent, _) = self.0.rsplit_once('/')?;
        Some(if parent.is_empty() {
            Self::root()
        } else {
            Self(parent.into())
        })
    }

    pub(crate) fn basename(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or_default()
    }

    pub(crate) fn within(&self, scope: &Self) -> bool {
        scope.0 == "/"
            || self == scope
            || self
                .0
                .strip_prefix(&scope.0)
                .is_some_and(|tail| tail.starts_with('/'))
    }

    pub(crate) fn root() -> Self {
        Self("/".into())
    }

    pub(crate) fn disk(&self) -> Result<DiskName> {
        if self.0 == "/" {
            return Err(invalid(
                "请将文件放入工作区内的数据盘目录，或通过 --folder /<数据盘> 指定提交位置",
            ));
        }
        DiskName::parse(self.0[1..].split('/').next().unwrap_or_default())
    }

    pub(crate) fn is_subfolder(&self) -> bool {
        self.0[1..].contains('/')
    }

    pub(crate) fn require_child(&self) -> Result<()> {
        if !self.is_subfolder() {
            return Err(invalid("此操作只可在数据盘内的子目录执行"));
        }
        Ok(())
    }
}

impl FileName {
    #[must_use]
    pub fn key(&self) -> String {
        self.0.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VersionNum(NonZeroU32);

impl VersionNum {
    pub(crate) const fn get(self) -> u32 {
        self.0.get()
    }

    /// # Errors
    ///
    /// Returns an error when the version number is zero.
    pub fn new(value: u32) -> Result<Self> {
        NonZeroU32::new(value)
            .map(Self)
            .ok_or_else(|| invalid("invalid version number"))
    }
}

impl Display for VersionNum {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

impl std::str::FromStr for VersionNum {
    type Err = super::Error;
    fn from_str(value: &str) -> Result<Self> {
        Self::new(
            value
                .parse()
                .map_err(|_| invalid("invalid version number"))?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{DiskName, FileName, FolderPath, Result, validate_tags};

    #[test]
    fn names_preserve_allowed_cjk_and_ascii_bytes() -> Result<()> {
        let name = "資料(一)-かな・カレーVersion.txt";
        assert_eq!(FileName::parse(name)?.as_str(), name);
        assert_eq!(DiskName::parse(name)?.as_str(), name);
        assert_eq!(
            FolderPath::parse(format!("/disk/{name}"))?.as_str(),
            format!("/disk/{name}")
        );
        validate_tags(&[format!(" {name} ")])?;
        for invalid in [
            "か\u{3099}",
            "图😀",
            "Café",
            "Москва",
            "name\u{00a0}",
            "ＡＢＣ",
        ] {
            assert!(FileName::parse(invalid).is_err(), "{invalid}");
            assert!(DiskName::parse(invalid).is_err(), "{invalid}");
            assert!(
                FolderPath::parse(format!("/disk/{invalid}")).is_err(),
                "{invalid}"
            );
            assert!(validate_tags(&[invalid.to_owned()]).is_err(), "{invalid}");
        }
        assert!(validate_tags(&["含/分隔符".into()]).is_err());
        Ok(())
    }

    #[test]
    fn folder_child_preserves_root_and_raw_names() -> Result<()> {
        let name = FileName::parse("が")?;
        assert_eq!(FolderPath::root().child(&name)?.as_str(), "/が");
        assert_eq!(
            FolderPath::parse("/Documents")?.child(&name)?.as_str(),
            "/Documents/が"
        );
        Ok(())
    }

    #[test]
    fn folder_child_enforces_the_combined_path_length() -> Result<()> {
        let segment = "a".repeat(255);
        let parent = FolderPath::parse(format!(
            "/{segment}/{segment}/{segment}/{}",
            "b".repeat(253)
        ))?;
        assert_eq!(parent.child(&FileName::parse("a")?)?.as_str().len(), 1024);
        assert!(parent.child(&FileName::parse("ab")?).is_err());
        Ok(())
    }
}
