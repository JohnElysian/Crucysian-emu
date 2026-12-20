//! Sample the universe's volume once per companion process.
pub(super) use crucysian_storage::volume::drive;
use std::{path::Path, sync::OnceLock};

pub(super) fn seek_penalty() -> Option<bool> {
    static RESULT: OnceLock<Option<bool>> = OnceLock::new();
    *RESULT.get_or_init(|| {
        let config = crucysian_tools::Config::load(crate::settings::DEFAULTS).ok()?;
        crucysian_storage::volume::seek_penalty(Path::new(&config.runtime.database))
    })
}
