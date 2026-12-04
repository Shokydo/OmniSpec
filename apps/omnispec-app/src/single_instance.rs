//! Один работающий лаунчер на профиль данных.
//!
//! Пока трей включён всегда, каждый новый процесс `OmniSpec.exe` добавлял в
//! область уведомлений свой значок: ярлык, «Пуск» и двойной щелчок по `.mrpack`
//! выглядели как несколько значков, которые «не стакаются». Поэтому первая
//! копия держит блокировку профиля, а повторный запуск передаёт ей аргументы
//! (файл `.mrpack`) и молча завершается.
//!
//! Канал — loopback-сокет с одноразовым токеном в файле профиля: сокет слушает
//! только `127.0.0.1`, а сторонний процесс без токена запрос не пройдёт.
//!
//! Исключение — перезапуск после обновления: новая копия запускается ещё до
//! выхода старой, поэтому передавать ей запуск нельзя. Такой процесс приходит
//! с `omnispec_core::update::HANDOFF_ENV` и дожидается освобождения профиля.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use omnispec_core::file_lock::FileLock;
use serde::{Deserialize, Serialize};

/// Блокировка профиля: файл не удаляется, освобождается закрытием дескриптора.
const LOCK_FILE: &str = ".omnispec-launcher.lock";
/// Адрес и токен уже запущенной копии. Пишется атомарно.
const ENDPOINT_FILE: &str = ".omnispec-launcher.ipc";

/// Сколько ждём, пока первая копия опубликует адрес: она держит блокировку
/// раньше, чем открывает сокет, поэтому файл может появиться на миг позже.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(10);
/// Предел одного запроса: хватает на длинный путь и несколько аргументов.
const MAX_REQUEST: u64 = 16 * 1024;
/// Файлов от одного запуска больше быть не может: оболочка передаёт один путь.
const MAX_FILES: usize = 8;

#[derive(Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    token: String,
}

#[derive(Serialize, Deserialize)]
struct ForwardRequest {
    token: String,
    files: Vec<String>,
}

/// Что делать этому процессу после проверки профиля.
pub enum Outcome {
    /// Процесс единственный: он держит блокировку и должен вызвать [`Primary::serve`].
    Primary(Primary),
    /// Запуск передан работающей копии, этот процесс должен завершиться.
    HandedOff,
}

/// Первая копия лаунчера: держит блокировку профиля и слушает канал.
pub struct Primary {
    _lock: FileLock,
    listener: TcpListener,
    token: String,
    endpoint_path: PathBuf,
}

impl Primary {
    /// Пытается стать единственной копией профиля, не дожидаясь освобождения.
    /// `Ok(None)` — профиль уже занят живым лаунчером.
    pub fn claim(root: &Path) -> std::io::Result<Option<Self>> {
        let Some(lock) = FileLock::try_acquire(&root.join(LOCK_FILE))? else {
            return Ok(None);
        };
        Self::with_lock(lock, root).map(Some)
    }

    fn with_lock(lock: FileLock, root: &Path) -> std::io::Result<Self> {
        // Слушаем только loopback и только свободный порт системы: брандмауэр
        // Windows не спрашивает разрешение для петлевого адреса.
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        let token = random_token();
        let endpoint_path = root.join(ENDPOINT_FILE);
        // Адрес публикуем только после блокировки: иначе второй процесс мог бы
        // узнать порт копии, которая ещё не готова принимать запросы.
        publish(&endpoint_path, &Endpoint {
            port: listener.local_addr()?.port(),
            token: token.clone(),
        })?;
        Ok(Self { _lock: lock, listener, token, endpoint_path })
    }

    /// Обрабатывает повторные запуски в фоновом потоке. `handler` получает
    /// файлы запроса (может быть пусто — тогда достаточно показать окно).
    pub fn serve<F>(self, handler: F) -> std::io::Result<()>
    where
        F: Fn(Vec<String>) + Send + 'static,
    {
        // Поля разбираем явно: замыкание Rust 2021 захватывает только
        // используемые поля, и молча выброшенная охрана освободила бы профиль
        // сразу после возврата из `serve` — второй запуск снова стал бы окном.
        let Self { _lock: guard, listener, token, endpoint_path } = self;
        std::thread::Builder::new()
            .name("omnispec-single-instance".into())
            .spawn(move || {
                // Блокировка живёт ровно столько, сколько слушает этот поток.
                let _guard = guard;
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    if let Some(files) = receive(stream, &token) {
                        handler(files);
                    }
                }
                // Файл адреса больше не нужен: блокировка уже освобождена.
                let _ = std::fs::remove_file(&endpoint_path);
            })?;
        Ok(())
    }
}

/// Решает судьбу этого процесса.
///
/// * `files` — что передать уже работающей копии (обычно один `.mrpack`).
/// * `handoff` — это перезапуск после обновления: работающая копия как раз
///   завершается, поэтому ждём блокировку, а не отдаём ей запуск.
pub fn claim(root: &Path, files: Vec<String>, handoff: bool) -> std::io::Result<Outcome> {
    if handoff {
        if let Some(primary) = wait_for_lock(root) {
            return primary.map(Outcome::Primary);
        }
    }
    if let Some(primary) = Primary::claim(root)? {
        return Ok(Outcome::Primary(primary));
    }
    // Профиль занят: передаём запуск и выходим. Ошибка передачи не повод
    // показывать второй значок в трее.
    match forward(root, files) {
        Ok(()) => Ok(Outcome::HandedOff),
        Err(error) => {
            eprintln!("[omnispec] запущенная копия не приняла запуск: {error}");
            // Она могла как раз завершаться: тогда занимаем профиль сами.
            match wait_for_lock(root) {
                Some(primary) => primary.map(Outcome::Primary),
                None => Ok(Outcome::HandedOff),
            }
        }
    }
}

/// Ждёт освобождения профиля (обновление или перезапуск).
/// `None` — блокировку так и держит живая копия.
fn wait_for_lock(root: &Path) -> Option<std::io::Result<Primary>> {
    match FileLock::acquire(&root.join(LOCK_FILE)) {
        Ok(lock) => Some(Primary::with_lock(lock, root)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(error) => Some(Err(error)),
    }
}

/// Передаёт аргументы уже запущенной копии.
fn forward(root: &Path, files: Vec<String>) -> std::io::Result<()> {
    let endpoint_path = root.join(ENDPOINT_FILE);
    let deadline = Instant::now() + FORWARD_TIMEOUT;
    loop {
        // Первая копия публикует адрес раньше, чем начинает слушать, поэтому
        // ошибку подключения повторяем до истечения срока.
        let error = match forward_once(&endpoint_path, &files) {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            return Err(error);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Пишет адрес атомарно, чтобы читатель никогда не увидел половину JSON.
fn publish(path: &Path, endpoint: &Endpoint) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_vec(endpoint)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&payload)?;
        file.flush()?;
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

fn read_endpoint(path: &Path) -> std::io::Result<Endpoint> {
    let payload = std::fs::read(path)?;
    serde_json::from_slice(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn forward_once(path: &Path, files: &[String]) -> std::io::Result<()> {
    let endpoint = read_endpoint(path)?;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(800))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let request = ForwardRequest { token: endpoint.token, files: files.to_vec() };
    let mut payload = serde_json::to_vec(&request)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;
    let mut reply = String::new();
    BufReader::new(stream.take(MAX_REQUEST)).read_line(&mut reply)?;
    if reply.trim_end() == "OK" {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "запущенный OmniSpec отклонил запрос",
        ))
    }
}

/// Читает один запрос и подтверждает его. `None` — это не наш клиент.
fn receive(mut stream: TcpStream, token: &str) -> Option<Vec<String>> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut line = String::new();
    BufReader::new(stream.try_clone().ok()?).take(MAX_REQUEST).read_line(&mut line).ok()?;
    let Ok(request) = serde_json::from_str::<ForwardRequest>(&line) else {
        let _ = stream.write_all(b"ERR\n");
        return None;
    };
    // Токен отделяет чужие локальные процессы; перебор по сети невозможен,
    // потому что сокет слушает только петлевой адрес.
    if request.token != token {
        let _ = stream.write_all(b"ERR\n");
        return None;
    }
    // Подтверждаем даже пустой список: второй процесс выходит спокойно, а
    // запущенный лаунчер всё равно показывает окно.
    let _ = stream.write_all(b"OK\n");
    Some(
        request
            .files
            .into_iter()
            .take(MAX_FILES)
            .filter(|file| plausible_file(file))
            .collect(),
    )
}

/// Не принимаем от второго процесса пути, которые нельзя открыть как файл.
fn plausible_file(path: &str) -> bool {
    !path.is_empty() && path.len() <= 4096 && !path.contains('\0') && Path::new(path).is_file()
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::fill(&mut bytes).is_err() {
        // Крайний случай: без случайности порт всё равно слушает только loopback.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let seed = format!("{nanos}:{}", std::process::id());
        let length = seed.len().min(bytes.len());
        bytes[..length].copy_from_slice(&seed.as_bytes()[..length]);
    }
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Read, Write};
    use std::path::PathBuf;
    use std::time::Duration;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir()
            .join(format!("omnispec-single-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn second_claim_is_refused_while_first_is_alive() {
        let root = temp_root("claim");
        let primary = Primary::claim(&root).unwrap().expect("first claim must win");
        assert!(Primary::claim(&root).unwrap().is_none(), "second claim must be refused");
        drop(primary);
        assert!(Primary::claim(&root).unwrap().is_some(), "released profile must be claimable");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn serving_keeps_the_profile_lock() {
        let root = temp_root("serving");
        let primary = Primary::claim(&root).unwrap().expect("first claim must win");
        primary.serve(|_| {}).unwrap();
        assert!(
            Primary::claim(&root).unwrap().is_none(),
            "the serving copy must keep holding the profile lock"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn forwarded_file_reaches_the_running_instance() {
        let root = temp_root("forward");
        let file = root.join("pack.mrpack");
        std::fs::write(&file, b"not a real pack").unwrap();
        let primary = Primary::claim(&root).unwrap().expect("first claim must win");
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<String>>();
        primary.serve(move |files| {
            let _ = sender.send(files);
        }).unwrap();

        let outcome = claim(&root, vec![file.display().to_string()], false).unwrap();
        assert!(matches!(outcome, Outcome::HandedOff), "second launch must hand off");
        let files = receiver.recv_timeout(Duration::from_secs(10)).expect("handler must run");
        assert_eq!(files, vec![file.display().to_string()]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn empty_forward_still_wakes_the_running_instance() {
        let root = temp_root("wake");
        let primary = Primary::claim(&root).unwrap().expect("first claim must win");
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<String>>();
        primary.serve(move |files| {
            let _ = sender.send(files);
        }).unwrap();

        assert!(matches!(claim(&root, Vec::new(), false).unwrap(), Outcome::HandedOff));
        assert!(receiver.recv_timeout(Duration::from_secs(10)).expect("handler must run").is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn update_restart_waits_for_the_old_copy() {
        let root = temp_root("handoff");
        let primary = Primary::claim(&root).unwrap().expect("first claim must win");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(primary);
        });

        let outcome = claim(&root, Vec::new(), true).unwrap();
        assert!(matches!(outcome, Outcome::Primary(_)), "handoff must become the single copy");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn foreign_token_is_rejected() {
        let root = temp_root("token");
        let primary = Primary::claim(&root).unwrap().expect("first claim must win");
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<String>>();
        primary.serve(move |files| {
            let _ = sender.send(files);
        }).unwrap();

        let endpoint = read_endpoint(&root.join(ENDPOINT_FILE)).unwrap();
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port));
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
        stream.write_all(b"{\"token\":\"wrong\",\"files\":[]}\n").unwrap();
        let mut reply = String::new();
        BufReader::new(stream.take(MAX_REQUEST)).read_line(&mut reply).unwrap();
        assert_eq!(reply.trim_end(), "ERR");
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err(), "handler must not run");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_file_is_not_forwarded() {
        let root = temp_root("missing");
        let primary = Primary::claim(&root).unwrap().expect("first claim must win");
        let (sender, receiver) = std::sync::mpsc::channel::<Vec<String>>();
        primary.serve(move |files| {
            let _ = sender.send(files);
        }).unwrap();

        claim(&root, vec![root.join("nope.mrpack").display().to_string()], false).unwrap();
        assert!(receiver.recv_timeout(Duration::from_secs(10)).expect("handler must run").is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
