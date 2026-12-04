//! The `$MIDENUP_HOME` advisory lock.
//!
//! Mutating operations take an exclusive `flock` on `$MIDENUP_HOME/.lock`; read-only ones take
//! nothing. This is not optional: `miden <cmd>` installs the current toolchain if it is missing, so
//! two `miden` invocations in two project directories are two concurrent writers against one
//! `MIDENUP_HOME`, with no user involved in making that happen.
//!
//! `flock` is released by the kernel when the process exits, so a crashed holder cannot wedge the
//! home directory -- which is why this is a lock file rather than a pid file. It does not protect a
//! `MIDENUP_HOME` shared over a network filesystem, which is unsupported.
//!
//! A second lock file, the format lease, guards the home format ([`crate::home_format`]). Every
//! command holds it shared until it finishes; a home conversion holds it exclusively. The order is
//! always format lease, then `HomeLock`, and a shared lease is never upgraded in place. A shared
//! lease opens an existing lease file read-only, so commands that only read work in a home they
//! cannot write to.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use fs4::FileExt;

/// How long to wait before telling the user why nothing is happening.
const NOTIFY_AFTER: Duration = Duration::from_secs(1);

/// How long to wait in total. A real operation can take minutes -- a `cargo install` of several
/// components is not quick -- so the cap is generous; it exists to fail rather than hang forever.
const TIMEOUT: Duration = Duration::from_secs(600);

/// How often to retry. Short enough to be imperceptible, long enough not to spin.
const POLL: Duration = Duration::from_millis(50);

/// How long to wait for the format lease. Its holders may be long-running tools, so this refuses
/// rather than waiting for them.
const LEASE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("failed to open the lock file '{path}': {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "timed out after {} minutes waiting for another midenup operation (pid {holder}) to \
         finish. If that process is gone, the lock is already released and retrying will succeed.",
        TIMEOUT.as_secs() / 60
    )]
    Timeout { holder: String },
    #[error(
        "another midenup or miden process is using '{}'. Retry once it has finished; running \
         tools are never stopped to make way.",
        home.display()
    )]
    LeaseBusy { home: PathBuf },
}

impl LockError {
    /// Whether the lock file could not be opened because its directory cannot be written to.
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            LockError::Open { source, .. } if matches!(
                source.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            )
        )
    }
}

/// An exclusive hold on `$MIDENUP_HOME`, released when dropped or when the process exits.
#[derive(Debug)]
pub struct HomeLock {
    file: std::fs::File,
}

impl Drop for HomeLock {
    fn drop(&mut self) {
        // Unlocking explicitly is not strictly required -- closing the descriptor releases the
        // lock -- but doing it here keeps the release at a point we control.
        let _ = FileExt::unlock(&self.file);
    }
}

/// A shared or exclusive hold on the home format, released when dropped or when the process exits.
#[derive(Debug)]
pub struct FormatLease {
    file: std::fs::File,
}

impl Drop for FormatLease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Where the lock lives.
pub fn lock_path(home: &Path) -> PathBuf {
    home.join(".lock")
}

/// Where the format lease lives.
pub fn lease_path(home: &Path) -> PathBuf {
    home.join(".format-lease")
}

/// Opens (creating if needed) a lock file and its parent directory.
fn open(path: &Path) -> Result<std::fs::File, LockError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|source| LockError::Open { path: path.to_path_buf(), source })?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|source| LockError::Open { path: path.to_path_buf(), source })
}

/// Opens the lease file for a shared lease: read-only when it exists, since a shared `flock` needs
/// no write access, so a command that only reads works in a home it cannot write to.
fn open_for_shared(path: &Path) -> Result<std::fs::File, LockError> {
    match std::fs::File::open(path) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => open(path),
        Err(source) => Err(LockError::Open { path: path.to_path_buf(), source }),
    }
}

/// Tries once to take the format lease shared, as every command does for as long as it runs. None
/// while a conversion holds it exclusively.
pub fn try_shared_lease(home: &Path) -> Result<Option<FormatLease>, LockError> {
    let file = open_for_shared(&lease_path(home))?;
    Ok(FileExt::try_lock_shared(&file).is_ok().then_some(FormatLease { file }))
}

/// Tries once to take the format lease exclusively, as a home conversion does. None while anyone
/// else holds it. The caller must hold no lease.
pub fn try_exclusive_lease(home: &Path) -> Result<Option<FormatLease>, LockError> {
    let file = open(&lease_path(home))?;
    Ok(FileExt::try_lock(&file).is_ok().then_some(FormatLease { file }))
}

/// Repeats `attempt` until it yields a value, telling the user after a moment why nothing is
/// happening and refusing with [`LockError::LeaseBusy`] after a bounded wait.
///
/// `attempt` decides what it is waiting for, so a wait for a lease can end as soon as what the
/// lease was wanted for is no longer needed, rather than when the lease is free.
pub fn wait_for_lease<T, E: From<LockError>>(
    home: &Path,
    mut attempt: impl FnMut() -> Result<Option<T>, E>,
) -> Result<T, E> {
    let start = Instant::now();
    let mut notified = false;

    loop {
        if let Some(taken) = attempt()? {
            return Ok(taken);
        }

        if start.elapsed() >= LEASE_TIMEOUT {
            return Err(LockError::LeaseBusy { home: home.to_path_buf() }.into());
        }

        if !notified && start.elapsed() >= NOTIFY_AFTER {
            crate::info!("waiting for another midenup or miden process to finish...");
            notified = true;
        }

        std::thread::sleep(POLL);
    }
}

/// Takes the exclusive lock, waiting for whoever holds it.
///
/// Blocks in a poll loop rather than a blocking `flock` call so that a wait can be explained: a
/// user who runs `miden` in a second terminal deserves to know it is waiting on the first, not to
/// watch it hang silently.
pub fn acquire(home: &Path) -> Result<HomeLock, LockError> {
    let path = lock_path(home);
    let mut file = open(&path)?;

    let start = Instant::now();
    let mut notified = false;

    loop {
        if FileExt::try_lock(&file).is_ok() {
            // Record who holds it, so a waiter can name the process it is waiting on. Purely
            // diagnostic: the lock itself is the `flock`, never the file's contents.
            let _ = file.set_len(0);
            let _ = write!(file, "{}", std::process::id());
            let _ = file.flush();
            return Ok(HomeLock { file });
        }

        if start.elapsed() >= TIMEOUT {
            return Err(LockError::Timeout { holder: holder_of(&path) });
        }

        if !notified && start.elapsed() >= NOTIFY_AFTER {
            crate::info!("waiting for another midenup operation to finish...");
            notified = true;
        }

        std::thread::sleep(POLL);
    }
}

/// The pid recorded by the current holder, for diagnostics only.
fn holder_of(path: &Path) -> String {
    let mut contents = String::new();
    std::fs::File::open(path)
        .and_then(|mut file| file.read_to_string(&mut contents))
        .ok()
        .map(|_| contents.trim().to_string())
        .filter(|contents| !contents.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_is_exclusive_and_released_on_drop() {
        let temp = tempdir::TempDir::new("lock").unwrap();
        let home = temp.path();

        let held = acquire(home).expect("should acquire");

        // A second *open* of the same file in this process contends exactly as another process
        // would: `flock` is per open file description, not per process.
        let other = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path(home))
            .unwrap();
        assert!(FileExt::try_lock(&other).is_err(), "the lock must exclude a second holder");

        drop(held);
        assert!(FileExt::try_lock(&other).is_ok(), "dropping the lock must release it");
    }

    #[test]
    fn the_holder_records_its_pid_for_diagnostics() {
        let temp = tempdir::TempDir::new("lock-pid").unwrap();
        let _held = acquire(temp.path()).expect("should acquire");
        assert_eq!(holder_of(&lock_path(temp.path())), std::process::id().to_string());
    }

    #[test]
    fn shared_leases_coexist_and_exclude_an_exclusive_one() {
        let temp = tempdir::TempDir::new("lease").unwrap();
        let home = temp.path();

        let first = try_shared_lease(home).unwrap().expect("should acquire");
        let second = try_shared_lease(home)
            .unwrap()
            .expect("shared leases must not block each other");
        assert!(
            try_exclusive_lease(home).unwrap().is_none(),
            "a shared holder must exclude a converter"
        );

        drop((first, second));
        assert!(
            try_exclusive_lease(home).unwrap().is_some(),
            "dropping the leases must release them"
        );
    }

    #[test]
    fn an_exclusive_lease_excludes_a_shared_one() {
        let temp = tempdir::TempDir::new("lease-exclusive").unwrap();
        let _held = try_exclusive_lease(temp.path()).unwrap().unwrap();
        assert!(try_shared_lease(temp.path()).unwrap().is_none());
    }

    #[test]
    fn a_busy_lease_is_refused_after_a_bounded_wait() {
        let temp = tempdir::TempDir::new("lease-busy").unwrap();
        let _held = try_shared_lease(temp.path()).unwrap().unwrap();
        let err = wait_for_lease(temp.path(), || try_exclusive_lease(temp.path()))
            .expect_err("must refuse while a holder is active");
        assert!(matches!(err, LockError::LeaseBusy { .. }), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_shared_lease_needs_no_write_access_once_the_lease_file_exists() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir::TempDir::new("lease-read-only").unwrap();
        let home = temp.path().join("home");
        drop(try_exclusive_lease(&home).unwrap().unwrap());
        std::fs::set_permissions(lease_path(&home), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();

        let shared = try_shared_lease(&home);
        let exclusive = try_exclusive_lease(&home);
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            shared.unwrap().is_some(),
            "a read-only lease file must still take a shared lease"
        );
        // Root ignores file modes, so only an unprivileged run can see the refusal.
        if let Err(err) = exclusive {
            assert!(err.is_read_only(), "{err}");
        }
    }

    /// Acquiring after a previous holder has gone must work, and must not be confused by the pid
    /// that holder left behind.
    #[test]
    fn a_released_lock_can_be_retaken() {
        let temp = tempdir::TempDir::new("lock-retake").unwrap();
        drop(acquire(temp.path()).unwrap());
        let _again = acquire(temp.path()).expect("must be retakeable");
        assert_eq!(holder_of(&lock_path(temp.path())), std::process::id().to_string());
    }
}
