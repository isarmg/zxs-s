use std::{env, fs, path::Path};

use serde_json::json;

use super::{Layout, Result, TempDir};
use crate::store::layout::parent;

#[test]
fn mounted_case_move_and_recovery_preserve_the_source() -> Result<()> {
    let Some(mount) = env::var_os("ZXS_TEST_CASE_MOVE_MOUNT") else {
        return Ok(());
    };
    let mount = Path::new(&mount).canonicalize()?;
    let (layout, _lock) = Layout::open(parent(&mount)?)?;
    let storage = layout.checkout_storage(&mount)?;
    assert_ne!(storage, layout.system, "fixture requires another mount");
    let original = mount.join("Report.txt");
    let renamed = mount.join("report.txt");
    fs::write(&original, b"working content")?;
    layout.rename_case(&original, &renamed)?;
    assert!(!original.try_exists()?);
    assert_eq!(fs::read(&renamed)?, b"working content");
    assert!(!layout.system.join("case-move").try_exists()?);

    // A normally admitted case move stopped with its complete payload still staged on the disk.
    let journal = layout.system.join("case-move");
    fs::create_dir(&journal)?;
    let side = TempDir::create(&storage)?;
    let parked = storage.join("parked-fixture");
    let record = json!({"source": layout.local(&renamed)?, "mounted_stage": side.id()?});
    fs::write(
        journal.join("mounted-source.json"),
        serde_json::to_vec(&record)?,
    )?;
    fs::rename(&renamed, side.child("payload"))?;
    fs::rename(parent(&side.child("payload"))?, &parked)?;
    assert!(layout.recover_case_move().is_err());
    assert!(journal.is_dir());
    assert_eq!(fs::read(parked.join("payload"))?, b"working content");
    let local = side.child("payload");
    fs::rename(parked, parent(&local)?)?;
    layout.recover_case_move()?;
    assert_eq!(fs::read(renamed)?, b"working content");
    assert!(!journal.try_exists()?);
    assert!(!parent(&local)?.try_exists()?);
    Ok(())
}
