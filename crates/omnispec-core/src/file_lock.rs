//! Межпроцессная advisory-блокировка данных одного профиля.
//!
//! Файл блокировки не удаляется после освобождения: иначе два процесса могли бы
//! открыть разные inode/handle с одинаковым именем и одновременно писать данные.
//! Закрытие дескриптора (в том числе при аварийном завершении) снимает блокировку.
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub struct FileLock {
    _file: File,
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

impl FileLock {
    /// Берёт блокировку сразу либо возвращает `Ok(None)`, если её уже держит
    /// другой процесс. Нужна там, где ожидание бессмысленно: например, при
    /// повторном запуске лаунчера второй процесс просто передаёт аргументы
    /// первому и выходит.
    pub fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        let file = open_lock_file(path)?;
        let contended = fs2::lock_contended_error().raw_os_error();
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Some(Self { _file: file })),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // Разные платформы сообщают о занятой блокировке либо кодом
                // системы, либо `WouldBlock`: обе формы означают одно и то же.
                Err(error)
                    if error.raw_os_error() == contended
                        || error.kind() == io::ErrorKind::WouldBlock =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub fn acquire(path: &Path) -> io::Result<Self> {
        let file = open_lock_file(path)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let contended = fs2::lock_contended_error().raw_os_error();
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Self { _file: file }),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error)
                    if error.raw_os_error() == contended
                        || error.kind() == io::ErrorKind::WouldBlock =>
                {
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, "другая копия OmniSpec слишком долго удерживает блокировку данных"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn lock_holder_process() {
        let Ok(root) = std::env::var("OMNISPEC_FILE_LOCK_CHILD") else { return; };
        let root = std::path::PathBuf::from(root);
        let _lock = FileLock::acquire(&root.join("test.lock")).unwrap();
        std::fs::write(root.join("ready"), b"ready").unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn try_acquire_reports_a_lock_held_by_another_descriptor() {
        let root = std::env::temp_dir().join(format!("omnispec-try-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("test.lock");
        let held = FileLock::try_acquire(&path).unwrap().expect("free lock must be acquired");
        // Второй дескриптор на тот же файл — та же ситуация, что и второй процесс.
        assert!(FileLock::try_acquire(&path).unwrap().is_none(), "held lock must not be acquired");
        drop(held);
        assert!(FileLock::try_acquire(&path).unwrap().is_some(), "released lock must be acquirable");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn lock_is_released_after_process_exit() {
        let root = std::env::temp_dir().join(format!("omnispec-process-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "file_lock::tests::lock_holder_process", "--nocapture"])
            .env("OMNISPEC_FILE_LOCK_CHILD", &root)
            .stdout(std::process::Stdio::null())
            .spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !root.join("ready").exists() && Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() { break; }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !root.join("ready").exists() {
            let _ = child.kill(); let _ = child.wait();
            panic!("lock-holder process did not start");
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let start = Instant::now();
        let guard = FileLock::acquire(&root.join("test.lock")).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5), "dead process held the lock");
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }
}
