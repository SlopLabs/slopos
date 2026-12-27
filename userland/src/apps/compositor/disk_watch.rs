//! Watches whether the disk still takes writes, on a thread of its own:
//! `statfs` waits for the disk's current work, and a frame must not.

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use slopos_abi::fs::UserStatfs;
use slopos_chrome_core::disk::{BESIDE, DiskState, NOTE};

const EVERY: Duration = Duration::from_secs(5);

pub struct DiskWatch(Arc<AtomicU8>);

impl DiskWatch {
    pub fn start() -> DiskWatch {
        let seen = Arc::new(AtomicU8::new(DiskState::Fine as u8));
        let told = seen.clone();
        let spawned = std::thread::Builder::new()
            .name("compositor-disk".into())
            .spawn(move || {
                loop {
                    if let Some(root) = statfs("/") {
                        let state = DiskState::of(
                            &root,
                            statfs(BESIDE).as_ref(),
                            std::path::Path::new(NOTE).exists(),
                        );
                        told.store(state as u8, Ordering::Relaxed);
                    }
                    std::thread::sleep(EVERY);
                }
            });
        if let Err(why) = spawned {
            log!("the disk is not watched: {why}");
        }
        DiskWatch(seen)
    }

    pub fn state(&self) -> DiskState {
        DiskState::from_u8(self.0.load(Ordering::Relaxed))
    }
}

fn statfs(path: &str) -> Option<UserStatfs> {
    let path = CString::new(path).ok()?;
    crate::syscall::fs::statfs_path(path.as_ptr()).ok()
}
