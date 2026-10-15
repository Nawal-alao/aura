//! One daemon per machine, decided by a lock the kernel holds.
//!
//! Two things open the sqlite store, and only one of them may exist: a daemon
//! (which restores the session on start) and `aura login` on a machine with no
//! daemon at all. Both take this lock before touching the store, so the second
//! one is refused instead of corrupting the first one's database.
//!
//! `flock` is released by the kernel when the holder's file descriptor closes,
//! which is exactly the semantics wanted: a daemon that crashed leaves no
//! cleanup behind, and the next start simply takes the lock.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::Context;

/// Where the lock lives: beside the socket, so both vanish together on reboot.
///
/// `aura.sock` becomes `aura.lock` in the same runtime directory.
pub fn lock_path(socket: &Path) -> PathBuf {
    socket.with_extension("lock")
}

/// Whether a daemon currently holds the lock.
///
/// The probe takes the lock and immediately gives it back, so it is itself a
/// claim: whichever of two racing probes wins may spawn a daemon, and that
/// daemon's own [`acquire`] is what actually arbitrates. A stale socket file
/// left by a crash answers `false` here, unlike a `test -S` on the path.
pub fn is_running(socket: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(socket))
    else {
        // No writable lock file means no daemon could have taken it either.
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            // The probe must not keep the claim it just made.
            let _ = file.unlock();
            false
        }
        Err(_) => true,
    }
}

/// Claims the lock, holding it for as long as the returned file is alive.
///
/// This is the daemon's first act, before it opens anything: whoever fails here
/// exits without having touched the store or the socket.
pub fn acquire(socket: &Path) -> anyhow::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(socket))
        .with_context(|| format!("opening {}", lock_path(socket).display()))?;
    set_owner_only(&file);
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("another aura-daemon is already running")
        }
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("holding {}", lock_path(socket).display()))
        }
    }
}

/// Narrows the lock to owner-only, so the socket's sibling is not readable by
/// other local users. The private runtime directory already keeps them out; this
/// is the same defense in depth as the store. Best effort.
fn set_owner_only(file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = file.set_permissions(std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!(%error, "could not tighten lock permissions");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{acquire, is_running, lock_path};

    /// One test only, so the fixed path cannot collide with a parallel test.
    #[test]
    fn the_lock_belongs_to_whoever_took_it() {
        let socket =
            std::env::temp_dir().join(format!("aura-instance-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(lock_path(&socket));

        assert!(!is_running(&socket), "nothing has claimed the lock yet");

        let held = acquire(&socket).expect("the first claim succeeds");
        assert!(
            is_running(&socket),
            "a held lock is what `aura` reads as \"a daemon is running\""
        );
        assert!(
            acquire(&socket).is_err(),
            "a second daemon must be refused before it opens the store"
        );

        drop(held);
        assert!(
            !is_running(&socket),
            "the kernel released the lock with the file, crash or not"
        );
        let _ = std::fs::remove_file(lock_path(&socket));
    }
}
