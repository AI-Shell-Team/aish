use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::executor::TurnExecutor;
use crate::protocol::RpcMessage;
use crate::service::AgentService;
use crate::store::AgentStore;

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub socket_path: PathBuf,
    pub db_path: PathBuf,
}

pub fn default_socket_path() -> Result<PathBuf, String> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(format!("/tmp/aish-{}", unsafe { libc::getuid() })));
    if !dir.exists() {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("create runtime dir {}: {e}", dir.display()))?;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let socket_dir = dir.join("aish");
    validate_socket_dir(&dir)?;
    Ok(socket_dir.join("agent.sock"))
}

pub fn default_db_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("aish")
        .join("agent.db")
}

fn validate_socket_dir(base: &Path) -> Result<(), String> {
    if base.starts_with("/run/user") {
        return Ok(());
    }
    if let Ok(meta) = std::fs::metadata(base) {
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::getuid() };
        if meta.uid() != uid {
            return Err(format!(
                "socket dir {:?} is not owned by uid {} (owned by {})",
                base,
                uid,
                meta.uid()
            ));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(format!(
                "socket dir {:?} is group/world accessible (mode {:o})",
                base,
                meta.mode()
            ));
        }
    }
    Ok(())
}

fn prepare_socket_dir(socket_path: &Path) -> Result<(), String> {
    let Some(parent) = socket_path.parent() else {
        return Err("agent socket path has no parent".into());
    };
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("create agent socket directory {}: {e}", parent.display()))?;
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn pid_path(socket_path: &Path) -> PathBuf {
    socket_path.with_extension("pid")
}

fn acquire_lock(socket_path: &Path) -> Result<File, String> {
    let lock_path = socket_path.with_extension("lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("open agent lock {}: {e}", lock_path.display()))?;
    // SAFETY: valid fd from a live File; LOCK_NB reports contention without blocking.
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err("agent daemon already running".into());
        }
        return Err(format!("lock agent daemon: {err}"));
    }
    Ok(file)
}

struct SocketFileGuard(PathBuf);

impl Drop for SocketFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct PidFileGuard(PathBuf);

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub struct DaemonHandle {
    pub socket_path: PathBuf,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl DaemonHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub async fn start_daemon(
    options: DaemonOptions,
    executor: Arc<dyn TurnExecutor>,
) -> Result<DaemonHandle, String> {
    prepare_socket_dir(&options.socket_path)?;
    let lock = acquire_lock(&options.socket_path)?;
    if options.socket_path.exists() {
        let _ = std::fs::remove_file(&options.socket_path);
    }
    let listener = UnixListener::bind(&options.socket_path)
        .map_err(|e| format!("bind agent socket {}: {e}", options.socket_path.display()))?;
    let _ = std::fs::set_permissions(&options.socket_path, std::fs::Permissions::from_mode(0o600));
    let pid_file = pid_path(&options.socket_path);
    let _ = std::fs::write(&pid_file, std::process::id().to_string());
    let _ = std::fs::set_permissions(&pid_file, std::fs::Permissions::from_mode(0o600));

    let store = AgentStore::open(&options.db_path)?;
    let service = Arc::new(AgentService::new(store, executor));
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    let socket_path = options.socket_path.clone();
    let task = tokio::spawn(async move {
        // Hold the singleton lock until all connection tasks are stopped and
        // the socket/pid files have been removed; declaration order makes the
        // guards drop before the lock on every exit path, including abort.
        let _lock = lock;
        let _socket_guard = SocketFileGuard(socket_path);
        let _pid_guard = PidFileGuard(pid_file);
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let service = Arc::clone(&service);
                            connections.spawn(async move {
                                run_connection(stream, service).await;
                            });
                        }
                        Err(error) => {
                            tracing::warn!(%error, "agent socket accept failed");
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        }
                    }
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        service.shutdown().await;
        drop(listener);
    });

    Ok(DaemonHandle {
        socket_path: options.socket_path,
        shutdown: Some(shutdown_tx),
        task: Some(task),
    })
}

pub async fn run_daemon(
    options: DaemonOptions,
    executor: Arc<dyn TurnExecutor>,
) -> Result<(), String> {
    let _handle = start_daemon(options, executor).await?;
    std::future::pending::<()>().await;
    Ok(())
}

async fn run_connection(stream: UnixStream, service: Arc<AgentService>) {
    let (reader, writer) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<RpcMessage>();
    let conn_id = service.register_connection(tx).await;

    let writer_task = tokio::spawn(async move {
        let mut writer = BufWriter::new(writer);
        while let Some(message) = rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&message) else {
                continue;
            };
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(reader).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let message: RpcMessage = match serde_json::from_str(line) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!(%error, "invalid agent rpc message");
                        continue;
                    }
                };
                if message.method.is_some() && message.id.is_some() {
                    service.handle_message(conn_id, message).await;
                }
            }
            Ok(None) => break,
            Err(error) => {
                tracing::debug!(%error, "agent connection read failed");
                break;
            }
        }
    }

    service.unregister_connection(conn_id).await;
    let _ = writer_task.await;
}
