//! Whether an earlier boot's crash is still news to this person. What they
//! have read is kept in their runtime directory, so a desktop that restarts
//! does not say it again.

use std::path::PathBuf;

use slopos_chrome_core::crash::{DIR, LastCrash, NAME};

fn read_mark() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("crash-read"))
}

pub fn unread() -> Option<LastCrash> {
    if read_mark().is_some_and(|mark| mark.exists()) {
        return None;
    }
    LastCrash::parse(&std::fs::read_to_string(format!("{DIR}/{NAME}")).ok()?)
}

pub fn mark_read() {
    if let Some(mark) = read_mark()
        && let Err(why) = std::fs::write(&mark, "")
    {
        log!("{}: {why}", mark.display());
    }
}
