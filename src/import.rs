//! Explicit, immutable-by-convention source snapshots, separate from user worktrees.
mod git;
#[cfg(test)]
mod tests;
mod tree;

use crate::{Failure, flows};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken as Stop;
use tree::Entry;

type Result<T> = std::result::Result<T, Failure>;

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    /// Public HTTPS Git repository on github.com, gitlab.com or bitbucket.org.
    url: String,
    /// Branch, tag or full commit SHA. Omit for remote HEAD.
    revision: Option<String>,
}

#[derive(serde::Serialize)]
pub(crate) struct Report {
    url: String,
    pub revision: String,
    pub project_path: PathBuf,
    pub snapshot_id: String,
    tree_files: usize,
    downloaded_files: usize,
    indexed_files: usize,
    parsed_files: usize,
    skipped: BTreeMap<String, usize>,
    reused: bool,
}

struct Source {
    url: String,
    name: String,
    revision: String,
}

impl Source {
    fn parse(url: &str, revision: Option<&str>) -> Result<Self> {
        const BAD: &str = "Укажите публичный HTTPS URL репозитория GitHub, GitLab или Bitbucket без учётных данных и параметров.";
        let (host, path) = url
            .strip_prefix("https://")
            .and_then(|s| s.split_once('/'))
            .ok_or(BAD)?;
        let path = path.strip_suffix('/').unwrap_or(path);
        let path = path.strip_suffix(".git").unwrap_or(path);
        let count = path.split('/').count();
        if !matches!(host, "github.com" | "gitlab.com" | "bitbucket.org")
            || count < 2
            || (count != 2 && host != "gitlab.com")
            || path.len() > 512
            || path.split('/').any(|p| {
                p.is_empty()
                    || p.starts_with(['.', '-'])
                    || tree::unsafe_name(&p.to_uppercase())
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        {
            return Err(BAD.into());
        }
        let revision = revision.unwrap_or("HEAD");
        if revision.len() > 512
            || revision.starts_with('-')
            || revision.ends_with('.')
            || revision.contains("..")
            || revision.contains("@{")
            || revision == "@"
            || revision
                .split('/')
                .any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock"))
            || revision
                .contains(|c: char| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
            || revision.starts_with("refs/")
                && !revision.starts_with("refs/heads/")
                && !revision.starts_with("refs/tags/")
            || matches!(revision, "refs/heads" | "refs/tags")
        {
            return Err("Укажите одну ветку, тег или полный SHA коммита.".into());
        }
        Ok(Self {
            url: format!("https://{host}/{path}.git"),
            name: path.rsplit('/').next().ok_or(BAD)?.to_owned(),
            revision: revision.to_owned(),
        })
    }
}

fn checkpoint(stop: &Stop) -> Result<()> {
    if stop.is_cancelled() {
        return Err("Импорт отменён.".into());
    }
    Ok(())
}

#[cfg(windows)]
fn available(dir: &Path) -> Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0;
    // SAFETY: null-terminated directory, writable u64 and two optional null outputs.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, null_mut(), null_mut()) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(free)
}

#[cfg(unix)]
fn available(dir: &Path) -> Result<u64> {
    let v = rustix::fs::statvfs(dir)?;
    Ok(v.f_bavail.saturating_mul(v.f_frsize))
}

fn check_space(files: &[Entry], free: u64) -> Result<()> {
    let required = files.iter().fold(16u64 * 1024 * 1024, |total, file| {
        total.saturating_add(file.size).saturating_add(4096)
    });
    if required > free {
        return Err(format!(
            "Недостаточно места. Требуется минимум {required} байт, доступно {free}."
        )
        .into());
    }
    Ok(())
}

fn extract(root: &Path, files: &[Entry], stream: &mut impl BufRead, stop: &Stop) -> Result<()> {
    let mut buffer = vec![0; 128 * 1024];
    for (written, file) in files.iter().enumerate() {
        checkpoint(stop)?;
        let mut header = String::new();
        stream.read_line(&mut header)?;
        if header != format!("{} blob {}\n", file.oid, file.size) {
            return Err(format!("Отсутствует объект Git для {}.", file.path).into());
        }
        let path = root.join(&file.path);
        fs::create_dir_all(path.parent().ok_or("Недопустимый путь")?)?;
        let mut output = File::create_new(&path).map_err(|e| {
            format!(
                "Не удалось создать {:?}. Снимок не опубликован. {e}",
                file.path
            )
        })?;
        let mut left = file.size;
        while left > 0 {
            checkpoint(stop)?;
            let len = left.min(buffer.len() as u64) as usize;
            stream.read_exact(&mut buffer[..len])?;
            if left == file.size {
                tree::check_pointer(&file.path, &buffer[..len.min(128)]).map_err(|e| {
                    format!(
                        "{e}. Записано во временную папку {written} из {}. Снимок не опубликован.",
                        files.len()
                    )
                })?;
            }
            output.write_all(&buffer[..len])?;
            left -= len as u64;
        }
        #[cfg(unix)]
        if file.executable {
            use std::os::unix::fs::PermissionsExt;
            output.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        let mut separator = [0];
        stream.read_exact(&mut separator)?;
        if separator[0] != b'\n' {
            return Err("Поток Git оборван.".into());
        }
    }
    if !stream.fill_buf()?.is_empty() {
        return Err("Лишние объекты Git.".into());
    }
    Ok(())
}

fn verify(root: &Path, files: &[Entry], stop: &Stop) -> Result<usize> {
    let mut verified = 0;
    let mut expected: HashSet<_> = files.iter().map(|f| f.path.as_str()).collect();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        checkpoint(stop)?;
        for entry in fs::read_dir(&dir)? {
            let item = entry?;
            let path = item.path();
            let name = path
                .strip_prefix(root)?
                .to_str()
                .ok_or("Путь не в UTF-8")?
                .replace('\\', "/");
            if !flows::plain(&dir, &path) {
                return Err("Недопустимая ссылка в снимке.".into());
            }
            if item.file_type()?.is_dir() {
                if name != ".codewaymark" {
                    dirs.push(path);
                }
            } else if !item.file_type()?.is_file() || !expected.remove(name.as_str()) {
                return Err(format!("Лишний файл в снимке {name:?}.").into());
            }
        }
    }
    if !expected.is_empty() {
        return Err("В снимке отсутствуют файлы Git.".into());
    }

    let args = [
        "--git-dir=../.objects",
        "hash-object",
        "--no-filters",
        "--stdin-paths",
    ];
    git::batch(
        root,
        &args,
        files.iter().map(|f| format!("./{}", f.path)),
        |stream| {
            let mut line = String::new();
            for file in files {
                checkpoint(stop)?;
                line.clear();
                stream.read_line(&mut line)?;
                if line.is_empty() {
                    return Err(format!("Git не смог прочитать {:?} для сверки.", file.path).into());
                }
                if line.trim_end() != file.oid {
                    return Err(
                        format!("Содержимое {:?} отличается от объекта Git.", file.path).into(),
                    );
                }
                verified += 1;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (fs::metadata(root.join(&file.path))?.permissions().mode() & 0o111 != 0)
                        != file.executable
                    {
                        return Err(format!("Изменены права файла {:?}.", file.path).into());
                    }
                }
            }
            if !stream.fill_buf()?.is_empty() {
                return Err("Лишние хеши Git.".into());
            }
            Ok(())
        },
    )?;
    Ok(verified)
}

fn storage() -> Result<PathBuf> {
    let directory = std::env::var_os("CODEWAYMARK_REPOSITORIES")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".codewaymark/repositories")))
        .filter(|dir| dir.is_absolute() && dir.parent().is_some())
        .ok_or("Задайте абсолютный каталог CODEWAYMARK_REPOSITORIES.")?;
    fs::create_dir_all(&directory)?;
    Ok(directory)
}

fn lock_snapshot(cache: &Path, id: &str, stop: &Stop) -> Result<File> {
    let path = cache.join(format!("{id}.lock"));
    if !flows::plain(cache, &path) {
        return Err("Недопустимый путь блокировки.".into());
    }
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    loop {
        checkpoint(stop)?;
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

fn prepare(cache: &Path, source: Source, stop: &Stop) -> Result<Report> {
    checkpoint(stop)?;
    let revision = git::resolve(cache, &source, stop)?;
    let snapshot_id = flows::digest(format!("{}\n{revision}", source.url).as_bytes());
    let _lease = lock_snapshot(cache, &snapshot_id, stop)?;
    let destination = cache.join(&snapshot_id);
    let stage = if destination.try_exists()? {
        None
    } else {
        Some(
            tempfile::Builder::new()
                .prefix(".import-")
                .tempdir_in(cache)?,
        )
    };
    let folder = stage.as_ref().map_or(destination.as_path(), |t| t.path());
    let root = folder.join(&source.name);
    let repo = folder.join(".objects");
    if !flows::plain(cache, &root) || !flows::plain(cache, &repo) {
        return Err("Недопустимый путь снимка.".into());
    }
    if stage.is_some() {
        check_space(&[], available(cache)?)?;
        git::fetch(&repo, &source.url, &revision, stop)?;
        fs::create_dir(&root)?;
    }
    let files = tree::parse(&git::listing(&repo, &revision)?)?;
    if stage.is_some() {
        check_space(&files, available(cache)?)?;
        git::batch(
            &repo,
            &["cat-file", "--batch"],
            files.iter().map(|f| f.oid.clone()),
            |stream| extract(&root, &files, stream, stop),
        )?;
    }
    let downloaded_files = verify(&root, &files, stop)?;
    checkpoint(stop)?;
    let (indexed_files, parsed_files, skipped) =
        flows::snapshot_index(&root, files.iter().map(|f| (f.path.as_str(), f.size)))?;
    checkpoint(stop)?;
    let reused = stage.is_none();
    if let Some(stage) = stage {
        if destination.try_exists()? {
            return Err(
                "Снимок одновременно опубликован другим запросом. Повторите импорт.".into(),
            );
        }
        fs::rename(stage.path(), &destination)?;
    }
    Ok(Report {
        url: source.url,
        revision,
        project_path: destination.join(source.name),
        snapshot_id,
        tree_files: files.len(),
        downloaded_files,
        indexed_files,
        parsed_files,
        skipped,
        reused,
    })
}

pub(crate) async fn run(request: Request) -> std::result::Result<Report, String> {
    let source =
        Source::parse(&request.url, request.revision.as_deref()).map_err(|e| e.to_string())?;
    let stop = Stop::new();
    let _guard = stop.clone().drop_guard();
    tokio::task::spawn_blocking(move || prepare(&storage()?, source, &stop))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}
