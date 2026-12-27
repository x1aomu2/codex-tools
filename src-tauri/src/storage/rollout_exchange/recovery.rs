use super::{
    create_private_sibling, file_identity, is_same_file, move_into_private_sibling,
    rename_flag_unsupported,
};
use crate::storage::{
    codex_rollout_walks, create_private_file, sync_parent_directory, temporary_path,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

const RECEIPT: &str = "pending.json";
const RETIRED: &str = "finished.json";
const CONTENT: &str = "prepared";
const OWNER: &str = "writer.json";
const ORIGINAL: &str = "original";
const LOCK: &str = "lock";

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
enum Operation {
    Copy,
    RestoreOriginal,
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    operation: Operation,
    filename: String,
    prepared_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cleanup_directory: Option<super::FileIdentity>,
}

pub(super) struct PendingWrite {
    directory: PathBuf,
    target: PathBuf,
    operation: Operation,
    prepared_bytes: Option<u64>,
    lock: Option<fs::File>,
}

impl PendingWrite {
    pub(super) fn copy(source: &Path, target: &Path) -> anyhow::Result<Self> {
        let mut pending = Self::new(target, Operation::Copy)?;
        let prepared = pending.prepared();
        let mut output = create_private_file(&prepared)?;
        pending.prepared_bytes = Some(io::copy(&mut fs::File::open(source)?, &mut output)?);
        output.sync_all()?;
        drop(output);
        pending.record()?;
        Ok(pending)
    }

    pub(super) fn detach(target: &Path) -> anyhow::Result<Self> {
        let mut pending = Self::new(target, Operation::RestoreOriginal)?;
        pending.record()?;
        if let Err(error) = move_into_private_sibling(target, &pending.original()) {
            pending.finish();
            return Err(error.into());
        }
        Ok(pending)
    }

    fn new(target: &Path, operation: Operation) -> anyhow::Result<Self> {
        target_filename(target)?;
        let directory = create_private_sibling(target)?;
        let lock = lock_record(&directory.join(LOCK), true)?;
        Ok(Self {
            directory,
            target: target.to_owned(),
            operation,
            prepared_bytes: None,
            lock: Some(lock),
        })
    }

    fn record(&self) -> anyhow::Result<()> {
        self.write_receipt(RECEIPT)?;
        sync_name(&self.target)?;
        Ok(())
    }

    fn write_receipt(&self, name: &str) -> anyhow::Result<()> {
        self.write_receipt_for(name, None)
    }

    fn write_receipt_for(
        &self,
        name: &str,
        cleanup_directory: Option<super::FileIdentity>,
    ) -> anyhow::Result<()> {
        write_record(
            &self.directory.join(name),
            &Receipt {
                operation: self.operation,
                filename: target_filename(&self.target)?.to_owned(),
                prepared_bytes: self.prepared_bytes,
                cleanup_directory,
            },
        )
    }

    pub(super) fn prepared(&self) -> PathBuf {
        self.directory.join(CONTENT)
    }

    pub(super) fn original(&self) -> PathBuf {
        self.directory.join(ORIGINAL)
    }

    pub(super) fn claim(&self, output: &fs::File) -> anyhow::Result<()> {
        // Record the identity of the descriptor opened with create_new before
        // the first byte lands at the public path.
        write_record(&self.directory.join(OWNER), &file_identity(output)?)
    }

    pub(super) fn finish(&mut self) {
        // Record that replay is no longer needed even if the old receipt is
        // locked or removing it fails. Leave that confirmation until cleanup
        // of the active record is durable.
        if let Err(error) = self.write_receipt(RETIRED) {
            tracing::warn!(%error, path = %self.directory.display(), "无法确认文件恢复记录已经结束");
        }
        self.cleanup_retired(None);
    }

    fn cleanup_retired(&mut self, cleanup_directory: Option<super::FileIdentity>) {
        if let Err(error) =
            self.remove_retired_files(cleanup_directory, |path| fs::remove_dir(path))
        {
            tracing::warn!(%error, path = %self.directory.display(), "文件恢复记录尚未清理");
        }
    }

    fn remove_retired_files(
        &mut self,
        cleanup_directory: Option<super::FileIdentity>,
        mut remove_dir: impl FnMut(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        // Any earlier attempt may have removed a prefix of these files.
        // Keep the completed receipt and its lock until cleanup can resume.
        let remove = |name| match fs::remove_file(self.directory.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
        let identity = directory_identity(&self.directory)?;
        if let Some(expected) = cleanup_directory {
            // A deferred receipt only owns its own two names. Even a file
            // called "prepared" must have arrived after the original cleanup.
            if expected != identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            for entry in fs::read_dir(&self.directory)? {
                let name = entry?.file_name();
                if name != LOCK && name != RETIRED {
                    return Err(io::ErrorKind::DirectoryNotEmpty.into());
                }
            }
        } else {
            remove(RECEIPT)?;
            sync_name(&self.directory.join(RECEIPT))?;
            if self.operation == Operation::Copy {
                remove(CONTENT)?;
                remove(OWNER)?;
            }
        }
        remove(RETIRED)?;
        drop(self.lock.take());
        remove(LOCK)?;
        if self.operation == Operation::RestoreOriginal && self.original().try_exists()? {
            return Ok(());
        }
        // A successful unlink can remain visible to RemoveDirectoryW until
        // the last handle closes. Only retry removing this *empty* directory.
        let mut delays = super::CLEANUP_RETRY_MS.iter().copied();
        let mut result = remove_dir(&self.directory);
        while matches!(&result, Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty) {
            let Some(delay) = delays.next() else { break };
            std::thread::sleep(std::time::Duration::from_millis(delay));
            if directory_identity(&self.directory)? != identity {
                return result;
            }
            result = remove_dir(&self.directory);
        }
        if let Err(error) = &result {
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            if let Err(reason) = self.defer_directory_cleanup(&identity, delays) {
                tracing::warn!(%reason, path = %self.directory.display(), "无法保留恢复目录的清理凭据");
            }
        }
        result
    }

    fn defer_directory_cleanup(
        &self,
        identity: &super::FileIdentity,
        mut delays: impl Iterator<Item = u64>,
    ) -> anyhow::Result<()> {
        // On Windows a deleted record can briefly appear under another name.
        // Spend only the remaining retry budget observing the directory. Never
        // infer ownership from the name or retry a denied removal.
        loop {
            if directory_identity(&self.directory)? != *identity {
                return Ok(());
            }
            if fs::read_dir(&self.directory)?.next().transpose()?.is_none() {
                break;
            }
            let Some(delay) = delays.next() else {
                return Ok(());
            };
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        let _lock = lock_record(&self.directory.join(LOCK), true)?;
        let current = directory_identity(&self.directory)?;
        anyhow::ensure!(
            current == *identity
                && !self.directory.join(RECEIPT).try_exists()?
                && !self.directory.join(RETIRED).try_exists()?,
            "恢复目录已变化，已停止清理"
        );
        self.write_receipt_for(RETIRED, Some(current))
    }

    fn reopen(directory: PathBuf) -> anyhow::Result<Option<Self>> {
        let marker = directory.join(RECEIPT);
        let retired = directory.join(RETIRED);
        if !retired.try_exists()? && !marker.try_exists()? {
            return Ok(None);
        }
        let lock = match lock_record(&directory.join(LOCK), false) {
            Ok(lock) => Some(lock),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !marker.try_exists()? => None,
            Err(error) => return Err(error.into()),
        };
        let completed = read_record::<Receipt>(&retired)?;
        let is_completed = completed.is_some();
        let receipt = match completed {
            Some(receipt) => Some(receipt),
            None => read_record(&marker)?,
        };
        let Some(receipt) = receipt else {
            return Ok(None);
        };
        anyhow::ensure!(
            is_completed || receipt.cleanup_directory.is_none(),
            "清理凭据不能用于恢复写入"
        );
        let filename = Path::new(&receipt.filename);
        let mut components = filename.components();
        anyhow::ensure!(
            matches!(components.next(), Some(Component::Normal(_)))
                && components.next().is_none()
                && filename.file_name() == Some(filename.as_os_str()),
            "文件恢复记录的目标名称无效：{}",
            directory.display()
        );
        let prefix = format!(".{}.", receipt.filename);
        anyhow::ensure!(
            directory
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(&prefix))
                .and_then(|name| name.strip_suffix(".codextools-original"))
                .is_some_and(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())),
            "文件恢复记录与目录不匹配：{}",
            directory.display()
        );
        // Older versions could remove the lock despite a failed finished.json
        // unlink. Validate that receipt, but never replay or clean an unlocked
        // directory. Missing locks on active records are still an error.
        if lock.is_none() {
            anyhow::ensure!(
                is_completed && !marker.try_exists()?,
                "文件恢复记录缺少锁文件：{}",
                directory.display()
            );
            tracing::warn!(path = %directory.display(), "已保留缺少锁文件的旧完成记录");
            return Ok(None);
        }
        let target = directory
            .parent()
            .ok_or_else(|| anyhow::anyhow!("文件恢复目录缺少上级目录"))?
            .join(filename);
        let mut pending = Self {
            directory,
            target,
            operation: receipt.operation,
            prepared_bytes: receipt.prepared_bytes,
            lock,
        };
        if is_completed {
            pending.cleanup_retired(receipt.cleanup_directory);
            return Ok(None);
        }
        Ok(Some(pending))
    }

    fn resume_copy(
        &mut self,
        may_write: &mut impl FnMut() -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        match fs::symlink_metadata(&self.target) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A copy can resume only the inode it already owns. A missing
                // destination may be unpublished or have been rolled back.
                self.finish();
                return Ok(());
            }
            Err(error) => return Err(error.into()),
            Ok(metadata) => anyhow::ensure!(
                metadata.is_file(),
                "目标路径无法用于文件恢复：{}",
                self.target.display()
            ),
        }
        let owner = read_record::<super::FileIdentity>(&self.directory.join(OWNER))?;
        let mut output = fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&self.target)?;
        let identity = file_identity(&output)?;
        anyhow::ensure!(
            owner.as_ref() == Some(&identity) && is_same_file(&output, &self.target)?,
            "无法确认目标属于未完成的写入，已保留当前文件：{}",
            self.target.display()
        );
        let mut prepared = open_regular(&self.prepared())?;
        let length = prepared.metadata()?.len();
        anyhow::ensure!(
            self.prepared_bytes == Some(length),
            "恢复副本的长度不完整：{}",
            self.prepared().display()
        );
        if self.target.extension().is_some_and(|ext| ext == "sqlite") {
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut sidecar = self.target.as_os_str().to_os_string();
                sidecar.push(suffix);
                anyhow::ensure!(
                    !Path::new(&sidecar).try_exists()?,
                    "SQLite 历史库正在使用，已保留恢复文件：{}",
                    self.target.display()
                );
            }
        }
        let written = output.metadata()?.len();
        anyhow::ensure!(
            written <= length,
            "目标文件包含外部追加，已保留当前文件：{}",
            self.target.display()
        );
        compare_prefix(&mut prepared, &mut output, written)?;
        anyhow::ensure!(
            may_write()? && is_same_file(&output, &self.target)?,
            "恢复目标已变化，已保留待恢复文件"
        );
        io::copy(&mut prepared, &mut output)?;
        output.sync_all()?;
        anyhow::ensure!(
            is_same_file(&output, &self.target)? && output.metadata()?.len() == length,
            "恢复期间目标文件发生变化：{}",
            self.target.display()
        );
        sync_name(&self.target)?;
        drop(output);
        drop(prepared);
        self.finish();
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn failed_directory_removal_can_resume_cleanup_without_replaying_the_write() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("live");
    fs::write(&source, b"completed copy").unwrap();
    let unknown = create_private_sibling(&target).unwrap();
    let mut pending = PendingWrite::copy(&source, &target).unwrap();
    let directory = pending.directory.clone();
    pending.write_receipt(RETIRED).unwrap();
    let error = pending
        .remove_retired_files(None, |dir| {
            assert_eq!(dir, directory);
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    drop(pending);
    assert!(!directory.join(RECEIPT).exists());
    fs::write(&target, b"external").unwrap();
    for _ in 0..2 {
        recover(
            temp.path(),
            || panic!("a completed operation must not request a write"),
            |_, _| panic!("never republish a completed write"),
        )
        .unwrap();
        assert!(
            !directory.exists(),
            "cleanup was lost after the last unlink"
        );
        assert!(unknown.is_dir());
        assert_eq!(fs::read(&target).unwrap(), b"external");
    }
}

#[cfg(test)]
#[test]
fn deferred_cleanup_waits_for_an_observed_name_to_disappear() {
    let temp = tempfile::tempdir().unwrap();
    let mut pending = PendingWrite::new(&temp.path().join("live"), Operation::Copy).unwrap();
    let identity = directory_identity(&pending.directory).unwrap();
    drop(pending.lock.take());
    let transient = pending.directory.join("PENDING.JSON.tmp");
    fs::rename(pending.directory.join(LOCK), &transient).unwrap();
    let moved = temp.path().join("external");
    // The name is real at the first scan. Only its owner moves it away.
    let delays = std::iter::once_with(|| {
        assert!(transient.is_file());
        assert!(!pending.directory.join(RETIRED).exists());
        fs::rename(&transient, &moved).unwrap();
        0
    })
    .chain(super::CLEANUP_RETRY_MS.iter().copied());
    pending.defer_directory_cleanup(&identity, delays).unwrap();
    assert!(moved.is_file());
    assert!(pending.directory.join(RETIRED).is_file());
    recover(
        temp.path(),
        || panic!("no replay"),
        |_, _| panic!("no publish"),
    )
    .unwrap();
    assert!(!pending.directory.exists());
    assert!(moved.is_file());
}

#[cfg(test)]
#[test]
fn deferred_directory_cleanup_never_removes_later_files() {
    for name in [RECEIPT, CONTENT, OWNER, ORIGINAL] {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::write(&source, b"old").unwrap();
        let mut pending = PendingWrite::copy(&source, &temp.path().join("live")).unwrap();
        pending.write_receipt(RETIRED).unwrap();
        let directory = pending.directory.clone();
        pending
            .remove_retired_files(None, |_| Err(io::ErrorKind::PermissionDenied.into()))
            .unwrap_err();
        drop(pending);
        assert!(directory.join(RETIRED).is_file());
        let external = directory.join(name);
        fs::write(&external, b"external").unwrap();
        recover(
            temp.path(),
            || panic!("no replay"),
            |_, _| panic!("no publish"),
        )
        .unwrap();
        assert_eq!(fs::read(&external).unwrap(), b"external");
    }
}

#[cfg(test)]
#[test]
fn failed_directory_removal_does_not_reclaim_a_reused_name() {
    for (replace_directory, failure) in [
        (true, io::ErrorKind::PermissionDenied),
        (true, io::ErrorKind::DirectoryNotEmpty),
        (false, io::ErrorKind::PermissionDenied),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::write(&source, b"data").unwrap();
        let mut pending = PendingWrite::copy(&source, &temp.path().join("live")).unwrap();
        pending.write_receipt(RETIRED).unwrap();
        let directory = pending.directory.clone();
        pending
            .remove_retired_files(None, |dir| {
                assert!(
                    !temp.path().join("moved").exists(),
                    "retried on a new directory"
                );
                if replace_directory {
                    fs::rename(dir, temp.path().join("moved")).unwrap();
                    fs::create_dir(dir).unwrap();
                } else {
                    fs::write(dir.join(CONTENT), b"foreign").unwrap();
                }
                Err(failure.into())
            })
            .unwrap_err();
        drop(pending);
        recover(
            temp.path(),
            || panic!("no replay"),
            |_, _| panic!("no publish"),
        )
        .unwrap();
        assert!(directory.is_dir());
        assert!(!directory.join(RETIRED).exists());
        assert!(!directory.join(LOCK).exists());
        if !replace_directory {
            assert_eq!(fs::read(directory.join(CONTENT)).unwrap(), b"foreign");
        }
    }
}

#[cfg(test)]
#[test]
fn deferred_directory_cleanup_is_bound_to_the_original_directory() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::write(&source, b"data").unwrap();
    let mut pending = PendingWrite::copy(&source, &temp.path().join("live")).unwrap();
    pending.write_receipt(RETIRED).unwrap();
    let directory = pending.directory.clone();
    pending
        .remove_retired_files(None, |_| Err(io::ErrorKind::PermissionDenied.into()))
        .unwrap_err();
    drop(pending);
    let moved = temp.path().join("moved");
    fs::rename(&directory, &moved).unwrap();
    fs::create_dir(&directory).unwrap();
    for name in [RETIRED, LOCK] {
        fs::copy(moved.join(name), directory.join(name)).unwrap();
    }
    recover(
        temp.path(),
        || panic!("no replay"),
        |_, _| panic!("no publish"),
    )
    .unwrap();
    assert!(directory.join(RETIRED).is_file());
    assert!(directory.join(LOCK).is_file());
}

#[cfg(all(windows, test))]
#[test]
fn copy_cleanup_retries_directory_not_empty_but_not_access_denied() {
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY};

    for code in [ERROR_DIR_NOT_EMPTY, ERROR_ACCESS_DENIED] {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::write(&source, b"history").unwrap();
        let mut pending = PendingWrite::copy(&source, &temp.path().join("live")).unwrap();
        pending.write_receipt(RETIRED).unwrap();
        let mut attempts = 0;
        let result = pending.remove_retired_files(None, |directory| {
            attempts += 1;
            if attempts == 1 {
                return Err(io::Error::from_raw_os_error(code.0 as i32));
            }
            fs::remove_dir(directory)
        });
        if code == ERROR_DIR_NOT_EMPTY {
            result.unwrap();
            // The real removal can itself encounter a delayed Windows unlink.
            assert!((2..=1 + super::CLEANUP_RETRY_MS.len()).contains(&attempts));
            assert!(!pending.directory.exists());
        } else {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(code.0 as i32));
            assert_eq!(attempts, 1);
        }
    }
}

fn directory_identity(path: &Path) -> io::Result<super::FileIdentity> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0);
    }
    let directory = options.open(path)?;
    if !directory.metadata()?.is_dir() || !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    file_identity(&directory)
}

fn lock_record(path: &Path, create: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(create);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }
        const LOCK_EXCLUSIVE: i32 = 2;
        const LOCK_NONBLOCKING: i32 = 4;
        // Dropping the descriptor also releases the lock, including on exit.
        if unsafe { flock(file.as_raw_fd(), LOCK_EXCLUSIVE | LOCK_NONBLOCKING) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

fn target_filename(target: &Path) -> anyhow::Result<&str> {
    target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("无法记录待恢复文件名：{}", target.display()))
}

fn open_regular(path: &Path) -> io::Result<fs::File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recovery file is not a regular file",
        ));
    }
    fs::File::open(path)
}

fn write_record(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let temporary = temporary_path(path);
    let mut file = create_private_file(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    crate::storage::replace_file(&temporary, path)?;
    sync_name(path)?;
    Ok(())
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    let file = match open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= 4096,
        "文件恢复记录超过长度限制：{}",
        path.display()
    );
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(super) fn sync_name(path: &Path) -> io::Result<()> {
    // Some removable volumes cannot fsync directories. Synced regular files
    // and name changes still support recovery after a process interruption.
    match sync_parent_directory(path) {
        Err(error) if rename_flag_unsupported(&error) => Ok(()),
        result => result,
    }
}

fn compare_prefix(
    prepared: &mut fs::File,
    output: &mut fs::File,
    mut remaining: u64,
) -> anyhow::Result<()> {
    let mut expected = [0_u8; 64 * 1024];
    let mut actual = [0_u8; 64 * 1024];
    while remaining > 0 {
        let count = remaining.min(expected.len() as u64) as usize;
        prepared.read_exact(&mut expected[..count])?;
        output.read_exact(&mut actual[..count])?;
        anyhow::ensure!(
            expected[..count] == actual[..count],
            "目标文件包含外部修改，已保留当前内容"
        );
        remaining -= count as u64;
    }
    Ok(())
}

pub(super) fn recover(
    home: &Path,
    mut may_write: impl FnMut() -> anyhow::Result<bool>,
    publish: impl Fn(&Path, &Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let is_recovery_dir = |path: &Path| {
        path.extension()
            .is_some_and(|extension| extension == "codextools-original")
    };
    let mut directories = BTreeSet::new();
    if !home.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(home)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && is_recovery_dir(&entry.path()) {
            directories.insert(entry.path().canonicalize()?);
        }
    }
    for walk in codex_rollout_walks(home) {
        let mut entries = walk.into_iter();
        while let Some(entry) = entries.next() {
            let Some(entry) = crate::storage::optional_rollout_entry(entry)? else {
                continue;
            };
            if entry.file_type().is_dir() && is_recovery_dir(entry.path()) {
                entries.skip_current_dir();
                directories.insert(entry.path().canonicalize()?);
            }
        }
    }
    let mut pending = Vec::new();
    for directory in directories {
        pending.extend(PendingWrite::reopen(directory)?);
    }
    // A partially copied replacement must finish before handling its displaced original.
    pending.sort_by_key(|pending| pending.operation);
    for mut entry in pending {
        anyhow::ensure!(may_write()?, "请退出 Codex 后恢复未完成的文件写入");
        let result = match entry.operation {
            Operation::Copy => entry.resume_copy(&mut may_write),
            Operation::RestoreOriginal => (|| -> anyhow::Result<()> {
                let original = entry.original();
                if !entry.target.try_exists()? && original.try_exists()? {
                    publish(&original, &entry.target)?;
                    sync_name(&entry.target)?;
                }
                entry.finish();
                Ok(())
            })(),
        };
        result.map_err(|error| {
            anyhow::anyhow!(
                "无法恢复 {}（{error}）。恢复文件保留在 {}。",
                entry.target.display(),
                entry.directory.display()
            )
        })?;
    }
    Ok(())
}
