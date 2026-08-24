use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Result;

pub(crate) struct LeaderGuard {
    _file: File,
}

impl LeaderGuard {
    pub(crate) fn try_acquire(db_path: &Path) -> Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path(db_path))?;

        match file.try_lock().map_err(std::io::Error::from) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

fn lock_path(db_path: &Path) -> PathBuf {
    let mut path = db_path.as_os_str().to_os_string();
    path.push(".leader.lock");
    path.into()
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::{LeaderGuard, lock_path};

    #[test]
    fn same_db_has_one_leader() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("graph.db");
        let _leader = LeaderGuard::try_acquire(&db_path).unwrap().unwrap();

        assert!(LeaderGuard::try_acquire(&db_path).unwrap().is_none());
    }

    #[test]
    fn different_dbs_have_independent_leaders() {
        let dir = tempdir().unwrap();
        let _first = LeaderGuard::try_acquire(&dir.path().join("first.db"))
            .unwrap()
            .unwrap();

        assert!(
            LeaderGuard::try_acquire(&dir.path().join("second.db"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn drop_permits_reacquire() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("graph.db");
        let leader = LeaderGuard::try_acquire(&db_path).unwrap().unwrap();

        drop(leader);

        assert!(LeaderGuard::try_acquire(&db_path).unwrap().is_some());
    }

    #[test]
    fn stale_sidecar_is_harmless() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("graph.db");
        let sidecar = lock_path(&db_path);
        std::fs::write(&sidecar, "stale").unwrap();

        let leader = LeaderGuard::try_acquire(&db_path).unwrap().unwrap();
        drop(leader);

        assert!(sidecar.exists());
    }
}
