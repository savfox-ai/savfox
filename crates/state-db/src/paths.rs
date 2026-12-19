use std::path::Path;

use arkret_canonical::Timestamp;

pub(crate) async fn file_modified_time_utc(path: &Path) -> Option<Timestamp> {
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    let updated_at = Timestamp::from_jiff(jiff::Timestamp::try_from(modified).ok()?);
    Some(updated_at.replace_nanosecond(0).unwrap_or(updated_at))
}
