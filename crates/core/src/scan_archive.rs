use crate::{
    files::SelectedFile,
    model::{now, uid, FileMeta, FileStorage, StoredFile},
    receiving::safe_name,
    storage::{Progress, MAX_EXACT_SIZE},
    App,
};
use serde::Deserialize;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempPath;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

#[derive(Deserialize)]
pub struct ArchiveEntry {
    path: Vec<String>,
    location: Option<String>,
    #[serde(default)]
    size: u64,
}

pub(crate) struct Archive {
    pub(crate) file: StoredFile,
    pub(crate) created_at: u64,
    pub(crate) path: Arc<TempPath>,
}

impl App {
    pub async fn archive_scan_directory(&self, directory: PathBuf) -> Result<SelectedFile, String> {
        let (name, entries) = tokio::task::spawn_blocking(move || read_directory(directory))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("无法读取目录：{e}"))?;
        self.archive_scan_entries(name, entries).await
    }

    pub async fn archive_scan_entries(
        &self,
        name: String,
        entries: Vec<ArchiveEntry>,
    ) -> Result<SelectedFile, String> {
        let root = safe_name(&name);
        let mut budget = 1024u64;
        let mut paths = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.path.is_empty() || entry.path.iter().any(|part| !crate::safe_filename(part)) {
                return Err("目录中含有无法打包的文件名".into());
            }
            let path = format!("{root}/{}", entry.path.join("/"));
            budget = budget
                .checked_add(entry.size)
                .and_then(|size| size.checked_add(160 + 2 * path.len() as u64))
                .filter(|size| *size <= MAX_EXACT_SIZE)
                .ok_or("目录过大")?;
            paths.push((path, entry));
        }
        let id = uid();
        let work = self.0.work.clone();
        let directory = work.to_string_lossy().into_owned();
        let reservation = self
            .0
            .space
            .reserve(vec![(id.clone(), directory.clone(), budget)])
            .await?;
        let progress = reservation
            .progress(&id, &directory)
            .ok_or("空间预留已结束")?;
        let app = self.clone();
        let runtime = tokio::runtime::Handle::current();
        let (path, size) = tokio::task::spawn_blocking(move || {
            write_archive(&work, &root, paths, &progress, |location| {
                if location.starts_with("content://") {
                    runtime.block_on(app.open_location(location))
                } else {
                    fs::File::open(location).map_err(|e| e.to_string())
                }
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("无法打包目录：{e}"))?;

        let name = safe_name(&format!("{name}.zip"));
        let mime = "application/zip".to_owned();
        let file = StoredFile {
            receive_target: None,
            meta: FileMeta {
                id: id.clone(),
                name: name.clone(),
                size,
                mime: mime.clone(),
            },
            path: path.to_path_buf(),
            complete: true,
            uploading: false,
            storage: FileStorage::Cache,
            downloaded: false,
        };
        self.0.scan.add_archive(
            id.clone(),
            Archive {
                file,
                created_at: now(),
                path: Arc::new(path),
            },
        )?;
        Ok(SelectedFile {
            source_id: id,
            name,
            size,
            mime,
        })
    }
}

fn read_directory(directory: PathBuf) -> anyhow::Result<(String, Vec<ArchiveEntry>)> {
    let directory = directory.canonicalize()?;
    let name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("目录")
        .to_owned();
    let mut pending = vec![(directory, Vec::new())];
    let mut entries = Vec::new();
    while let Some((folder, relative)) = pending.pop() {
        for entry in folder.read_dir()? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("目录中含有无法打包的文件名"))?;
            let mut path = relative.clone();
            path.push(name);
            let location = entry.path();
            let metadata = location.symlink_metadata()?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                anyhow::ensure!(
                    metadata.file_attributes() & 0x400 == 0,
                    "目录中包含链接或挂载点"
                );
            }
            if metadata.is_dir() {
                pending.push((location, path.clone()));
                entries.push(ArchiveEntry {
                    path,
                    location: None,
                    size: 0,
                });
            } else if metadata.is_file() {
                let location = location
                    .into_os_string()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("目录路径无法读取"))?;
                entries.push(ArchiveEntry {
                    path,
                    location: Some(location),
                    size: metadata.len(),
                });
            } else {
                anyhow::bail!("目录中包含链接或特殊文件");
            }
        }
    }
    Ok((name, entries))
}

fn write_archive(
    work: &Path,
    root: &str,
    entries: Vec<(String, ArchiveEntry)>,
    progress: &Progress,
    open: impl Fn(&str) -> Result<fs::File, String>,
) -> anyhow::Result<(TempPath, u64)> {
    let mut temporary = tempfile::Builder::new()
        .prefix("scan-")
        .suffix(".zip")
        .tempfile_in(work)?;
    let mut zip = ZipWriter::new(temporary.as_file_mut());
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    zip.add_directory(root, options)?;
    let mut buffer = vec![0; 128 * 1024];
    let mut written = 0;
    let mut checked = Instant::now();
    for (path, entry) in entries {
        let Some(location) = entry.location else {
            zip.add_directory(path, options)?;
            continue;
        };
        let input = open(&location).map_err(anyhow::Error::msg)?;
        zip.start_file(path, options.large_file(entry.size >= u32::MAX.into()))?;
        let mut count = 0;
        let mut input = input.take(entry.size + 1);
        loop {
            let bytes = input.read(&mut buffer)?;
            if bytes == 0 {
                break;
            }
            count += bytes as u64;
            anyhow::ensure!(count <= entry.size, "打包时有文件大小发生变化，请重试");
            zip.write_all(&buffer[..bytes])?;
            written += bytes as u64;
            progress.set(written);
            if checked.elapsed() >= Duration::from_millis(500) {
                progress.check().map_err(anyhow::Error::msg)?;
                checked = Instant::now();
            }
        }
        anyhow::ensure!(count == entry.size, "打包时有文件大小发生变化，请重试");
    }
    zip.finish()?;
    let size = temporary.as_file().metadata()?.len();
    Ok((temporary.into_temp_path(), size))
}
