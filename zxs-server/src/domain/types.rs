use std::fmt::{Display, Formatter};
use std::num::NonZeroU32;

use serde::{Deserialize, Deserializer, Serialize};

use super::name_policy::{validate_component, validate_tag};
use super::{Error, MAX_PATH_BYTES, Result, invalid};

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
            pub fn parse(value: impl Into<String>) -> Result<Self> {
                let value = value.into();
                ($validate)(&value)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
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

fn folder(value: &str) -> Result<()> {
    if value == "/" {
        return Ok(());
    }
    let path = value
        .strip_prefix('/')
        .filter(|_| value.len() <= MAX_PATH_BYTES)
        .ok_or_else(|| Error::InvalidName("invalid folder path".into()))?;
    path.split('/').try_for_each(validate_component)
}

text_type!(ContainerId, |v| hex(v, 32), "invalid container ID");
text_type!(TxId, |v| hex(v, 32), "invalid temporary transaction ID");
text_type!(RecycleId, |v| hex(v, 32), "invalid recycle ID");
text_type!(DiskId, |v| hex(v, 32), "invalid disk ID");
text_type!(DiskName, validate_component);
text_type!(Blake3Hash, |v| hex(v, 64), "invalid BLAKE3 hash");
text_type!(SessionToken, |v| hex(v, 64), "invalid session token");
text_type!(FolderPath, folder);
text_type!(FileName, validate_component);
text_type!(TagName, validate_tag);

impl FolderPath {
    pub fn root() -> Self {
        Self("/".into())
    }

    pub fn child(&self, name: &FileName) -> Result<Self> {
        let path = format!("{}/{name}", self.0.trim_end_matches('/'));
        if path.len() > MAX_PATH_BYTES {
            return Err(Error::InvalidName("invalid folder path".into()));
        }
        Ok(Self(path))
    }

    pub fn parent(&self) -> Option<Self> {
        let (parent, name) = self.0.rsplit_once('/')?;
        (!name.is_empty()).then(|| Self(if parent.is_empty() { "/" } else { parent }.into()))
    }

    pub fn disk(&self) -> Result<DiskName> {
        let name = self
            .0
            .split('/')
            .nth(1)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| invalid("select a registered data disk"))?;
        DiskName::parse(name)
    }

    pub fn require_child(&self) -> Result<()> {
        self.0[1..]
            .contains('/')
            .then_some(())
            .ok_or_else(|| invalid("disk roots are managed by init and sync-disks"))
    }
}

impl std::str::FromStr for FolderPath {
    type Err = super::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VersionNum(NonZeroU32);

impl VersionNum {
    pub const FIRST: Self = Self(NonZeroU32::MIN);

    pub fn new(value: u32) -> Result<Self> {
        NonZeroU32::new(value)
            .map(Self)
            .ok_or_else(|| invalid("invalid version number"))
    }

    pub fn get(self) -> u32 {
        self.0.get()
    }

    pub fn next(self) -> Result<Self> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or_else(|| super::Error::Conflict("version number exhausted".into()))
    }
}

impl Display for VersionNum {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(&self.0, f)
    }
}

pub fn sort_tags(mut tags: Vec<TagName>) -> Vec<TagName> {
    tags.sort_unstable();
    tags.dedup();
    tags
}

#[cfg(test)]
mod tests {
    use crate::domain::Result;

    use super::{DiskName, FileName, FolderPath, TagName, VersionNum};

    #[test]
    fn names_preserve_allowed_utf8_bytes() -> Result<()> {
        let name = "资料々・カレー (Draft) が.txt";
        assert_eq!(FileName::parse(name)?.as_str(), name);
        assert_eq!(
            FolderPath::parse(format!("/disk/{name}"))?.as_str(),
            format!("/disk/{name}")
        );
        assert_eq!(DiskName::parse(name)?.as_str(), name);
        assert_eq!(
            TagName::parse(format!(" {name} "))?.as_str(),
            format!(" {name} ")
        );
        for value in [
            "Cafe\u{301}",
            "Café",
            "图😀",
            "ΠΡΟΣ",
            "Москва",
            "ｶﾅ",
            "か\u{3099}",
            "name\u{00a0}",
            "ＡＢＣ",
            "封面/图",
        ] {
            assert!(FileName::parse(value).is_err(), "{value}");
            assert!(DiskName::parse(value).is_err(), "{value}");
            assert!(TagName::parse(value).is_err(), "{value}");
        }
        for value in [
            "Cafe\u{301}",
            "图😀",
            "ΠΡΟΣ",
            "ｶﾅ",
            "name\u{00a0}",
            "ＡＢＣ",
        ] {
            assert!(
                FolderPath::parse(format!("/disk/{value}")).is_err(),
                "{value}"
            );
        }
        Ok(())
    }

    #[test]
    fn identities_reject_invalid_paths_and_version_overflow() -> Result<()> {
        for folder in ["", "docs", "/docs/", "/docs//x", "/docs/..", "/bad\\name"] {
            assert!(FolderPath::parse(folder).is_err(), "{folder}");
        }
        for file in ["", ".", "..", ".ZXS", "docs/a", "docs\\a", "bad\nname"] {
            assert!(FileName::parse(file).is_err(), "{file}");
        }
        assert_ne!(FileName::parse("Photo.JPG")?, FileName::parse("photo.jpg")?);
        let name = FileName::parse("文档")?;
        assert_eq!(FolderPath::root().child(&name)?.as_str(), "/文档");
        assert!(FileName::parse("文档/分支").is_err());
        assert!(VersionNum::new(0).is_err());
        assert!(VersionNum::new(u32::MAX)?.next().is_err());
        Ok(())
    }

    #[test]
    fn child_counts_the_complete_path_in_utf8_bytes() -> Result<()> {
        let segment = FileName::parse("文".repeat(85))?;
        let mut parent = FolderPath::root();
        for _ in 0..3 {
            parent = parent.child(&segment)?;
        }
        let parent = parent.child(&FileName::parse("a".repeat(252))?)?;
        assert_eq!(parent.child(&FileName::parse("ab")?)?.as_str().len(), 1024);
        assert!(parent.child(&FileName::parse("文")?).is_err());
        Ok(())
    }
}
