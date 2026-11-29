mod apply;
mod archive;
mod header;
mod pack;
mod rules;
#[cfg(test)]
mod tests;
mod worktree;

use crate::domain::{Error, FileName, LocalPath, Result, invalid};

pub use apply::{Checkout, plan_bundle, plan_retirement};
pub use archive::Bundle;
pub use pack::pack;
pub(crate) use rules::{
    ScannedMember, check_source, collect, collect_for_commit, init_bundle, manifest_path,
};
pub use worktree::{finish_bundle, remove_empty, retain_members};

#[must_use]
pub fn zip_stem(name: &str) -> Option<&str> {
    let (stem, suffix) = name.rsplit_once('.')?;
    suffix.eq_ignore_ascii_case("zip").then_some(stem)
}

// ZIP members are local archive paths, not workspace tracking keys.
fn member_key(path: &LocalPath) -> String {
    path.as_str().to_lowercase()
}

pub(crate) fn require_bundle_suffix(name: &str) -> Result<()> {
    zip_stem(name)
        .map(|_| ())
        .ok_or_else(|| Error::LocalConflict(format!("目录包名称须以 .zip 结尾，请检查「{name}」")))
}

pub(crate) fn bundle_name(name: &FileName) -> Result<FileName> {
    if zip_stem(name.as_str()).is_some() {
        return Ok(name.clone());
    }
    FileName::parse(format!("{name}.zip"))
}

// Use the same uncompressed-size budget before creating and before extracting a bundle.
struct SizeBudget {
    used: u64,
    limit: u64,
}

impl SizeBudget {
    fn new(entries: usize) -> Result<Self> {
        if entries > 200_000 {
            return Err(invalid("目录包超过 200,000 项"));
        }
        let limit = match std::env::var("ZXS_MAX_BUNDLE_BYTES") {
            Ok(value) => value
                .parse()
                .map_err(|_| invalid("ZXS_MAX_BUNDLE_BYTES must be a byte count"))?,
            Err(std::env::VarError::NotPresent) => 64 * 1024 * 1024 * 1024,
            Err(error) => return Err(invalid(error.to_string())),
        };
        Ok(Self { used: 0, limit })
    }

    fn include(&mut self, size: u64) -> Result<()> {
        self.used = self
            .used
            .checked_add(size)
            .filter(|size| *size <= self.limit)
            .ok_or_else(|| invalid(format!("目录包解压体积超过 {} 字节", self.limit)))?;
        Ok(())
    }
}
