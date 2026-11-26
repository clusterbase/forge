use std::{
    fs::{File, OpenOptions},
    path::Path,
    time::{Duration, Instant},
};

use super::AuthError;

const SESSION_LOCK_TIMEOUT: Duration = Duration::from_secs(35);
const RETRY_INTERVAL: Duration = Duration::from_millis(50);

pub(super) struct AuthLock {
    _file: File,
}

impl AuthLock {
    pub(super) fn login(state_directory: &Path) -> Result<Self, AuthError> {
        Self::acquire(state_directory, None)
    }

    pub(super) fn refresh(state_directory: &Path) -> Result<Self, AuthError> {
        Self::acquire(state_directory, Some(SESSION_LOCK_TIMEOUT))
    }

    pub(super) fn logout(state_directory: &Path) -> Result<Self, AuthError> {
        Self::acquire(state_directory, Some(SESSION_LOCK_TIMEOUT))
    }

    fn acquire(state_directory: &Path, timeout: Option<Duration>) -> Result<Self, AuthError> {
        std::fs::create_dir_all(state_directory)
            .map_err(|error| AuthError::Lock(error.to_string()))?;
        let path = state_directory.join("session.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| AuthError::Lock(error.to_string()))?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    let Some(timeout) = timeout else {
                        return Err(AuthError::Lock(
                            "another Forge session change is already in progress".to_owned(),
                        ));
                    };
                    let elapsed = started.elapsed();
                    if elapsed >= timeout {
                        return Err(AuthError::Lock(
                            "timed out waiting for another Forge process to change the session"
                                .to_owned(),
                        ));
                    }
                    std::thread::sleep(RETRY_INTERVAL.min(timeout.saturating_sub(elapsed)));
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(AuthError::Lock(error.to_string()));
                }
            }
        }
    }
}
