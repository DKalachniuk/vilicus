use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use vilicus_protocol::{FILE_CHUNK_SIZE, FileReply, FileRequest, Uuid};

use crate::{Client, MachineConfig, Wake, connection::file_connection};

#[derive(Clone, PartialEq, Debug)]
pub enum Progress {
    Requesting,
    NeedsDirectory {
        base: String,
        error: String,
    },
    Receiving {
        name: String,
        written: u64,
        total: u64,
    },
    Finished(PathBuf),
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct FileTarget {
    pub session: Uuid,
    pub path: String,
    pub project: Option<String>,
    pub task: Option<String>,
    pub local: bool,
}

pub struct Download {
    progress: watch::Receiver<Progress>,
    directories: mpsc::Sender<String>,
    worker: JoinHandle<()>,
}

impl Download {
    pub fn progress(&self) -> Progress {
        self.progress.borrow().clone()
    }
    pub fn retry_from(&self, directory: String) {
        let _ = self.directories.try_send(directory);
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Client {
    /// Start a transfer into the system Downloads directory or a caller-supplied downloads root.
    pub fn download(
        &self,
        machine: usize,
        target: FileTarget,
        downloads_root: Option<PathBuf>,
    ) -> Download {
        let state = self.lock(machine);
        let config = state.config.clone();
        let last = state.last_address.clone();
        let was_relayed = state.via.is_some();
        drop(state);
        let wake = self.wake.clone();
        let (sender, progress) = watch::channel(Progress::Requesting);
        let report = Reporter {
            progress: sender,
            wake,
        };
        let (directories, mut rx) = mpsc::channel(1);
        let worker = self.runtime.as_ref().unwrap().spawn(async move {
            let result = receive(
                config,
                last,
                was_relayed,
                &target,
                downloads_root,
                &report,
                &mut rx,
            )
            .await;
            report.set(match result {
                Ok(path) => Progress::Finished(path),
                Err(message) => Progress::Failed(message),
            });
        });
        Download {
            progress,
            directories,
            worker,
        }
    }
}

struct Reporter {
    progress: watch::Sender<Progress>,
    wake: Wake,
}
impl Reporter {
    fn set(&self, state: Progress) {
        self.progress.send_replace(state);
        (self.wake)();
    }
}

async fn receive(
    config: MachineConfig,
    last: Option<String>,
    was_relayed: bool,
    target: &FileTarget,
    downloads_root: Option<PathBuf>,
    report: &Reporter,
    directories: &mut mpsc::Receiver<String>,
) -> Result<PathBuf, String> {
    if !target.local && (config.key.is_none() || config.id.is_none()) {
        return Err("Join the machine network to download over an encrypted connection".into());
    }
    let mut conn = file_connection(&config, last.as_deref(), was_relayed).await?;
    let transfer = Uuid::new_v4();
    let mut base_override = None;
    let (path, name, size) = loop {
        let action = FileRequest::Resolve {
            session: target.session,
            path: target.path.clone(),
            base: base_override.take(),
        };
        let location = conn.file_request(transfer, action).await?;
        match location {
            FileReply::Location {
                path,
                name,
                size,
                error: None,
                ..
            } => {
                break (PathBuf::from(path), name, size);
            }
            FileReply::Location {
                path,
                base: Some(base),
                error: Some(reason),
                ..
            } => {
                report.set(Progress::NeedsDirectory {
                    base,
                    error: format!("{path}: {reason}"),
                });
                let directory = tokio::time::timeout(Duration::from_secs(290), directories.recv())
                    .await
                    .map_err(|_| "File request expired".to_string())?
                    .ok_or("Download cancelled")?;
                base_override = Some(directory);
                report.set(Progress::Requesting);
            }
            FileReply::Location {
                path,
                error: Some(reason),
                ..
            } => return Err(format!("{path}: {reason}")),
            FileReply::Failed { reason } => return Err(reason),
            _ => return Err("Expected file details".into()),
        }
    };
    if target.local {
        return Ok(path);
    }
    let directory = downloads_root
        .or_else(dirs::download_dir)
        .or_else(|| dirs::home_dir().map(|p| p.join("Downloads")))
        .ok_or("Couldn't locate your Downloads folder")?;
    let (mut partial, folder) = tokio::task::block_in_place(|| {
        let folder = task_folder(&directory, target)?;
        Ok::<_, io::Error>((NamedTempFile::new_in(&folder)?, folder))
    })
    .map_err(|e| e.to_string())?;
    let name = component(&name, "download");
    let mut written = 0;
    let mut last_report = std::time::Instant::now();
    report.set(Progress::Receiving {
        name: name.clone(),
        written,
        total: size,
    });
    loop {
        let reply = conn
            .file_request(transfer, FileRequest::Read { offset: written })
            .await?;
        match reply {
            FileReply::Chunk { offset, data }
                if offset == written
                    && !data.is_empty()
                    && data.len() <= FILE_CHUNK_SIZE
                    && data.len() as u64 <= size - written =>
            {
                tokio::task::block_in_place(|| partial.write_all(&data))
                    .map_err(|e| e.to_string())?;
                written += data.len() as u64;
                if last_report.elapsed() >= Duration::from_millis(75) || written == size {
                    report.set(Progress::Receiving {
                        name: name.clone(),
                        written,
                        total: size,
                    });
                    last_report = std::time::Instant::now();
                }
            }
            FileReply::Complete if written == size => break,
            FileReply::Failed { reason } => return Err(reason),
            _ => return Err("Incomplete or out-of-order file transfer".into()),
        }
    }
    tokio::task::block_in_place(|| publish(partial, &folder, &name)).map_err(|e| e.to_string())
}

fn component(value: &str, fallback: &str) -> String {
    let value = value.trim().trim_end_matches([' ', '.']);
    if value.is_empty() {
        return fallback.into();
    }
    let mut name = value
        .chars()
        .map(|c| {
            if c.is_control() || r#"<>:"/\|?*"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            s.len() == 1 && s.as_bytes()[0].is_ascii_digit() || matches!(s, "¹" | "²" | "³")
        })
    }) {
        name.insert(0, '_');
    }
    name
}

fn task_folder(downloads: &Path, target: &FileTarget) -> io::Result<PathBuf> {
    fs::create_dir_all(downloads)?;
    let mut folder = downloads.to_owned();
    for name in [
        "Vilicus".into(),
        component(target.project.as_deref().unwrap_or(""), "Other sessions"),
        component(target.task.as_deref().unwrap_or(""), "No task"),
    ] {
        folder.push(name);
        match fs::create_dir(&folder) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        // Reject links and junctions in these three app-controlled path components.
        let meta = fs::symlink_metadata(&folder)?;
        #[cfg(windows)]
        let redirected = {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        };
        #[cfg(not(windows))]
        let redirected = meta.is_symlink();
        if redirected || !meta.is_dir() {
            return Err(io::Error::other(
                "Download destination is not a local task folder",
            ));
        }
    }
    Ok(folder)
}

fn publish(mut partial: NamedTempFile, folder: &Path, name: &str) -> io::Result<PathBuf> {
    partial.as_file_mut().sync_all()?;
    let path = Path::new(name);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for n in 0u64.. {
        let dest = if n == 0 {
            folder.join(name)
        } else {
            folder.join(format!("{stem} ({n}){ext}"))
        };
        match partial.persist_noclobber(&dest) {
            Ok(_) => return Ok(dest),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => partial = e.file,
            Err(e) => return Err(e.error),
        }
    }
    unreachable!()
}
