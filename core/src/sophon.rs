use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use md5::{Digest, Md5};
use prost::Message;
use serde::Deserialize;

use crate::api::agent;
use crate::util::{err, free_space, human_size, md5_file, md5_str, Error, Result, Speed, Task};

const BUILD_API: &str = "https://sg-public-api.hoyoverse.com/downloader/sophon_chunk/api/getBuild";
const WORKERS: usize = 8;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Branch {
    package_id: String,
    branch: String,
    password: String,
    pub tag: String,
}

impl Branch {
    pub fn available(&self) -> bool {
        !self.package_id.is_empty() && !self.branch.is_empty() && !self.tag.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize)]
struct BuildResponse {
    retcode: i32,
    message: String,
    data: Option<Build>,
}

#[derive(Clone, Debug, Deserialize)]
struct Build {
    build_id: String,
    tag: String,
    manifests: Vec<Category>,
}

#[derive(Clone, Debug)]
pub(crate) struct Release {
    branch: Branch,
    build: Build,
}

impl Release {
    pub fn fetch(branch: Branch) -> Result<Self> {
        let build = Self::fetch_build(&branch, &branch.tag)?;
        Ok(Self { branch, build })
    }

    fn fetch_build(branch: &Branch, version: &str) -> Result<Build> {
        let response: BuildResponse = agent()
            .get(BUILD_API)
            .query("package_id", &branch.package_id)
            .query("branch", &branch.branch)
            .query("password", &branch.password)
            .query("tag", version)
            .call()
            .map_err(|_| {
                Error(format!(
                    "could not reach HoYoPlay for the Sophon build for {version}"
                ))
            })?
            .into_json()?;
        if response.retcode != 0 {
            return err(format!("Sophon build for {version}: {}", response.message));
        }
        let build = response.data.ok_or("HoYoPlay returned no Sophon build")?;
        if build.tag != version
            || !build
                .manifests
                .iter()
                .any(|category| category.matching_field == "game")
        {
            return err(format!(
                "HoYoPlay returned no matching Sophon build for {version}"
            ));
        }
        Ok(build)
    }

    pub fn for_version(&self, version: &str) -> Result<Self> {
        if version == self.version() {
            return Ok(self.clone());
        }
        let build = Self::fetch_build(&self.branch, version)?;
        Ok(Self {
            branch: self.branch.clone(),
            build,
        })
    }

    pub fn version(&self) -> &str {
        &self.build.tag
    }

    fn categories(&self, voices: &[String]) -> Vec<&Category> {
        self.build
            .manifests
            .iter()
            .filter(|category| {
                let field = category.matching_field.as_str();
                // The main game and separately listed content use "game" and numeric IDs.
                field == "game"
                    || (!field.is_empty() && field.bytes().all(|c| c.is_ascii_digit()))
                    || voices.iter().any(|voice| {
                        field == voice
                            || field
                                .strip_prefix(voice)
                                .is_some_and(|s| s.starts_with('-'))
                    })
            })
            .collect()
    }

    pub fn sizes(&self, voices: &[String]) -> (u64, u64) {
        self.categories(voices)
            .iter()
            .fold((0, 0), |(download, install), category| {
                (
                    download + category.stats.compressed_size,
                    install + category.stats.uncompressed_size,
                )
            })
    }

    fn ready_marker(&self, dir: &Path, voices: &[String]) -> PathBuf {
        staging_dir(dir).join(md5_str(&format!(
            "{}/{}",
            self.build.build_id,
            voices.join(",")
        )))
    }

    pub fn is_ready(&self, dir: &Path, voices: &[String]) -> bool {
        self.ready_marker(dir, voices).is_file()
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Category {
    matching_field: String,
    manifest: ManifestInfo,
    manifest_download: DownloadInfo,
    chunk_download: DownloadInfo,
    stats: Stats,
}

#[derive(Clone, Debug, Deserialize)]
struct ManifestInfo {
    id: String,
    checksum: String,
    #[serde(deserialize_with = "number")]
    compressed_size: u64,
    #[serde(deserialize_with = "number")]
    uncompressed_size: u64,
}

#[derive(Clone, Debug, Deserialize)]
struct Stats {
    #[serde(deserialize_with = "number")]
    compressed_size: u64,
    #[serde(deserialize_with = "number")]
    uncompressed_size: u64,
}

fn number<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<u64, D::Error> {
    String::deserialize(d)?
        .parse()
        .map_err(serde::de::Error::custom)
}

#[derive(Clone, Debug, Deserialize)]
struct DownloadInfo {
    url_prefix: String,
    url_suffix: String,
    compression: u32,
    encryption: u32,
}

impl DownloadInfo {
    fn fetch(
        &self,
        http: &ureq::Agent,
        name: &str,
        packed: u64,
        size: u64,
        checksum: &str,
        mut on_bytes: impl FnMut(u64) -> Result<()>,
    ) -> Result<Vec<u8>> {
        if self.encryption != 0 || !matches!(self.compression, 0 | 1) {
            return err("unsupported Sophon compression or encryption");
        }
        if name.is_empty()
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || !self.url_prefix.starts_with("https://")
        {
            return err("invalid Sophon download URL");
        }
        let url = format!(
            "{}/{}{}",
            self.url_prefix.trim_end_matches('/'),
            name,
            self.url_suffix
        );
        let mut bytes = Vec::new();
        let mut reader = http
            .get(&url)
            .call()?
            .into_reader()
            .take(packed.saturating_add(1));
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            on_bytes(count as u64)?;
            bytes.extend_from_slice(&buffer[..count]);
        }
        if bytes.len() as u64 != packed {
            return err(format!("incorrect Sophon download size for {name}"));
        }
        let content = if self.compression == 1 {
            let mut decoded = Vec::new();
            zstd::stream::read::Decoder::new(bytes.as_slice())?
                .take(size.saturating_add(1))
                .read_to_end(&mut decoded)?;
            decoded
        } else {
            bytes
        };
        if !matches_checksum(&content, size, checksum) {
            return err(format!("Sophon checksum mismatch for {name}"));
        }
        Ok(content)
    }
}

// Wire fields from the Sophon manifest format documented by Hi3Helper.Sophon.
#[derive(Message)]
struct FileManifest {
    #[prost(message, repeated, tag = "1")]
    assets: Vec<Asset>,
}

#[derive(Message)]
struct Asset {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, repeated, tag = "2")]
    chunks: Vec<Chunk>,
    #[prost(uint32, tag = "3")]
    kind: u32,
    #[prost(uint64, tag = "4")]
    size: u64,
    #[prost(string, tag = "5")]
    checksum: String,
}

#[derive(Message)]
struct Chunk {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    checksum: String,
    #[prost(uint64, tag = "3")]
    offset: u64,
    #[prost(uint64, tag = "4")]
    compressed_size: u64,
    #[prost(uint64, tag = "5")]
    size: u64,
}

fn matches_checksum(bytes: &[u8], size: u64, checksum: &str) -> bool {
    bytes.len() as u64 == size && hex::encode(Md5::digest(bytes)).eq_ignore_ascii_case(checksum)
}

fn valid_checksum(checksum: &str) -> bool {
    checksum.len() == 32 && checksum.bytes().all(|c| c.is_ascii_hexdigit())
}

impl Asset {
    fn validate(&mut self) -> Result<()> {
        self.name = self.name.replace('\\', "/");
        if self
            .name
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == ".." || p.contains([':', '\0']))
            || self.name.split('/').next().is_some_and(|p| {
                p.eq_ignore_ascii_case(".ariatmp")
                    || p.eq_ignore_ascii_case(".asahiro-download.lock")
                    || p.eq_ignore_ascii_case("config.ini")
            })
        {
            return err(format!("invalid Sophon file path: {}", self.name));
        }
        self.chunks.sort_unstable_by_key(|c| c.offset);
        let mut end = 0u64;
        for chunk in &self.chunks {
            if end != chunk.offset
                || chunk.size == 0
                || chunk.compressed_size == 0
                || !valid_checksum(&chunk.checksum)
            {
                return err(format!("invalid Sophon chunk layout for {}", self.name));
            }
            end = end
                .checked_add(chunk.size)
                .ok_or("Sophon file size overflow")?;
        }
        if end != self.size || !valid_checksum(&self.checksum) {
            return err(format!(
                "invalid Sophon file size or checksum for {}",
                self.name
            ));
        }
        Ok(())
    }
}

fn retry<T>(task: &Task, mut run: impl FnMut() -> Result<T>) -> Result<T> {
    for delay in [1, 2, 4] {
        task.check()?;
        match run() {
            Ok(value) => return Ok(value),
            Err(error) => {
                task.log(format!("Retrying Sophon download: {error}"));
                std::thread::sleep(Duration::from_secs(delay));
            }
        }
    }
    task.check()?;
    run()
}

fn parallel_map<T: Sync, U: Send>(
    items: &[T],
    f: impl Fn(&T) -> Result<U> + Sync,
) -> Result<Vec<U>> {
    let next = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..WORKERS.min(items.len()) {
            let (f, next, stopped) = (&f, &next, &stopped);
            workers.push(scope.spawn(move || {
                let mut results = Vec::new();
                while !stopped.load(Ordering::Relaxed) {
                    let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    match f(item) {
                        Ok(result) => results.push(result),
                        Err(error) => {
                            stopped.store(true, Ordering::Relaxed);
                            return Err(error);
                        }
                    }
                }
                Ok(results)
            }));
        }
        let mut results = Vec::new();
        for worker in workers {
            results.extend(
                worker
                    .join()
                    .map_err(|_| Error("Sophon worker failed".into()))??,
            );
        }
        Ok(results)
    })
}

struct PlannedAsset<'a> {
    asset: Asset,
    download: &'a DownloadInfo,
}

fn load_assets<'a>(
    task: &Task,
    http: &ureq::Agent,
    release: &'a Release,
    voices: &[String],
) -> Result<BTreeMap<String, PlannedAsset<'a>>> {
    let categories = release.categories(voices);
    let assets = parallel_map(&categories, |category| {
        let info = &category.manifest;
        let bytes = retry(task, || {
            category.manifest_download.fetch(
                http,
                &info.id,
                info.compressed_size,
                info.uncompressed_size,
                &info.checksum,
                |_| task.check_cancel(),
            )
        })?;
        let manifest = FileManifest::decode(bytes.as_slice())
            .map_err(|e| Error(format!("invalid Sophon manifest {}: {e}", info.id)))?;
        let mut assets = Vec::new();
        for mut asset in manifest.assets {
            if asset.kind != 0 || asset.checksum.is_empty() {
                continue;
            }
            asset.validate()?;
            assets.push(PlannedAsset {
                asset,
                download: &category.chunk_download,
            });
        }
        Ok(assets)
    })?;
    let mut by_path = BTreeMap::<String, PlannedAsset<'_>>::new();
    for planned in assets.into_iter().flatten() {
        let key = planned.asset.name.to_lowercase();
        if let Some(prior) = by_path.get(&key) {
            if !prior
                .asset
                .checksum
                .eq_ignore_ascii_case(&planned.asset.checksum)
            {
                return err(format!(
                    "conflicting Sophon manifests for {}",
                    planned.asset.name
                ));
            }
        } else {
            by_path.insert(key, planned);
        }
    }
    if !by_path.contains_key(&crate::game::EXECUTABLE.to_ascii_lowercase()) {
        return err("Sophon manifests are missing the game executable");
    }
    Ok(by_path)
}

fn staging_dir(dir: &Path) -> PathBuf {
    dir.join(".ariatmp").join("sophon")
}

pub(crate) fn installing_marker(dir: &Path) -> PathBuf {
    staging_dir(dir).join("installing")
}

pub(crate) fn mark_installing(dir: &Path) -> Result<()> {
    let staging = safe_path(dir, ".ariatmp/sophon")?;
    fs::create_dir_all(&staging)?;
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(installing_marker(dir))?;
    Ok(())
}

pub(crate) fn finish_install(dir: &Path) -> Result<()> {
    match fs::remove_file(installing_marker(dir)) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    clean_staging(dir);
    Ok(())
}

pub(crate) fn save_version(dir: &Path, config: &str) -> Result<()> {
    let staging = safe_path(dir, ".ariatmp/sophon")?;
    fs::create_dir_all(&staging)?;
    let temp = staging.join("config.ini");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    file.write_all(config.as_bytes())?;
    file.sync_all()?;
    fs::rename(temp, dir.join("config.ini"))?;
    clean_staging(dir);
    Ok(())
}

fn clean_staging(dir: &Path) {
    let _ = fs::remove_dir(staging_dir(dir));
    let _ = fs::remove_dir(dir.join(".ariatmp"));
}

pub(crate) fn lock(dir: &Path) -> Result<File> {
    fs::create_dir_all(dir)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(".asahiro-download.lock"))?;
    // The open file keeps the advisory lock until the operation completes.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return err("another operation is already changing this game folder");
    }
    Ok(file)
}

fn safe_path(dir: &Path, relative: &str) -> Result<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => {
                return err(format!(
                    "Sophon cannot write through a symlink: {}",
                    path.display()
                ))
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path)
}

fn file_matches(task: &Task, path: &Path, asset: &Asset) -> Result<bool> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() && meta.len() == asset.size => {
            Ok(md5_file(path, |_| task.check())?.eq_ignore_ascii_case(&asset.checksum))
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn local_chunk(file: &File, offset: u64, chunk: &Chunk, buf: &mut Vec<u8>) -> Result<bool> {
    // Checking the length first also avoids reading unallocated space at the end of partial files.
    let len = file.metadata()?.len();
    if offset.checked_add(chunk.size).is_none_or(|end| end > len) {
        return Ok(false);
    }
    buf.resize(
        usize::try_from(chunk.size).map_err(|_| "Sophon chunk is too large")?,
        0,
    );
    file.read_exact_at(buf, offset)?;
    Ok(matches_checksum(buf, chunk.size, &chunk.checksum))
}

pub(crate) enum Mode {
    Install,
    Update,
    Predownload,
    Verify,
}

impl Mode {
    fn stage_only(&self) -> bool {
        matches!(self, Self::Predownload)
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Install => "Installing",
            Self::Update => "Updating",
            Self::Predownload => "Pre-downloading",
            Self::Verify => "Verifying and repairing",
        }
    }
}

struct Transfer<'a> {
    task: &'a Task,
    http: &'a ureq::Agent,
    dir: &'a Path,
    stage: PathBuf,
    progress: Mutex<TransferProgress<'a>>,
    mode: Mode,
}

struct TransferProgress<'a> {
    task: &'a Task,
    processed: u64,
    total: u64,
    downloaded: u64,
    speed: Speed,
    last_report: Option<Instant>,
}

impl<'a> TransferProgress<'a> {
    fn new(task: &'a Task, total: u64) -> Self {
        Self {
            task,
            processed: 0,
            total,
            downloaded: 0,
            speed: Speed::new(),
            last_report: None,
        }
    }

    fn advance(&mut self, bytes: u64) {
        self.processed += bytes;
        self.report(false);
    }

    fn download(&mut self, bytes: u64) {
        self.downloaded += bytes;
        self.report(false);
    }

    fn report(&mut self, finished: bool) {
        let now = Instant::now();
        if !finished
            && self
                .last_report
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(100))
        {
            return;
        }
        self.last_report = Some(now);
        let rate = self.speed.push(self.downloaded);
        let mut detail = format!("Sophon  {} downloaded", human_size(self.downloaded));
        if !finished && rate >= 1.0 {
            detail.push_str(&format!("  ·  {}/s", human_size(rate as u64)));
        }
        let fraction = if finished {
            1.0
        } else {
            (self.processed as f64 / self.total.max(1) as f64).min(1.0)
        };
        self.task.progress(Some(fraction), detail);
    }
}

impl Transfer<'_> {
    fn sync_file(&self, planned: &PlannedAsset<'_>, previous: Option<&Asset>) -> Result<bool> {
        let task = self.task;
        task.check()?;
        let asset = &planned.asset;
        let dest = safe_path(self.dir, &asset.name)?;
        let temp = self
            .stage
            .join(md5_str(&format!("{}/{}", asset.name, asset.checksum)));
        if file_matches(task, &dest, asset)? {
            if !self.mode.stage_only() {
                let _ = fs::remove_file(temp);
            }
            self.progress.lock().unwrap().advance(asset.size);
            return Ok(false);
        }

        let staged = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        let needed = asset.size.saturating_sub(staged.metadata()?.len());
        if let Some(free) = free_space(&temp) {
            if needed > free {
                return err(format!(
                    "not enough disk space for {}: {} needed, {} free",
                    asset.name,
                    human_size(needed),
                    human_size(free)
                ));
            }
        }

        let old = match File::open(&dest) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let old_offsets: HashMap<_, _> = previous
            .into_iter()
            .flat_map(|file| &file.chunks)
            .map(|c| (c.checksum.as_str(), c.offset))
            .collect();
        let mut buffer = Vec::new();
        for chunk in &asset.chunks {
            task.check()?;
            if !local_chunk(&staged, chunk.offset, chunk, &mut buffer)? {
                let mut reused = false;
                if let Some(file) = &old {
                    let offset = old_offsets
                        .get(chunk.checksum.as_str())
                        .copied()
                        .unwrap_or(chunk.offset);
                    reused = local_chunk(file, offset, chunk, &mut buffer)?
                        || (offset != chunk.offset
                            && local_chunk(file, chunk.offset, chunk, &mut buffer)?);
                }
                if !reused {
                    buffer = retry(task, || {
                        planned.download.fetch(
                            self.http,
                            &chunk.name,
                            chunk.compressed_size,
                            chunk.size,
                            &chunk.checksum,
                            |bytes| {
                                self.progress.lock().unwrap().download(bytes);
                                task.check_cancel()
                            },
                        )
                    })?;
                }
                staged.write_all_at(&buffer, chunk.offset)?;
            }
            self.progress.lock().unwrap().advance(chunk.size);
        }
        staged.set_len(asset.size)?;
        if !file_matches(task, &temp, asset)? {
            fs::remove_file(&temp)?;
            return err(format!("Sophon file checksum mismatch for {}", asset.name));
        }
        if !self.mode.stage_only() {
            fs::create_dir_all(dest.parent().ok_or("missing Sophon file parent")?)?;
            staged.sync_all()?;
            fs::rename(&temp, &dest)?;
        }
        Ok(true)
    }
}

pub(crate) fn sync(
    task: &Task,
    dir: &Path,
    release: &Release,
    previous: Option<(&Release, &str)>,
    voices: &[String],
    mode: Mode,
) -> Result<()> {
    task.status(format!(
        "Reading Sophon manifests for {}",
        release.version()
    ));
    let http = agent();
    let target = load_assets(task, &http, release, voices)?;
    let source_release = previous
        .filter(|(_, version)| *version != release.version())
        .and_then(|(previous, version)| match previous.for_version(version) {
            Ok(old) => Some(old),
            Err(e) => {
                task.log(format!("Previous Sophon build unavailable: {e}"));
                None
            }
        });
    let mut source = BTreeMap::new();
    if let Some(old) = &source_release {
        match load_assets(task, &http, old, voices) {
            Ok(assets) => source = assets,
            Err(e) => task.log(format!("Previous Sophon manifests unavailable: {e}")),
        }
    }
    task.check()?;
    let staging = safe_path(dir, ".ariatmp/sophon")?;
    fs::create_dir_all(&staging)?;
    let label = mode.label();
    let total = target.values().map(|plan| plan.asset.size).sum();
    let transfer = Transfer {
        task,
        http: &http,
        dir,
        stage: staging,
        progress: Mutex::new(TransferProgress::new(task, total)),
        mode,
    };
    task.phase(if matches!(transfer.mode, Mode::Verify) {
        "repair"
    } else {
        "sync"
    });
    task.status(format!("{label} Zenless Zone Zero {}", release.version()));
    transfer.progress.lock().unwrap().report(false);
    let assets = target.iter().collect::<Vec<_>>();
    let counts = parallel_map(&assets, |(key, asset)| {
        let previous = source.get(*key).map(|p| &p.asset);
        transfer.sync_file(asset, previous)
    })?;
    task.check()?;
    if transfer.mode.stage_only() {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(release.ready_marker(dir, voices))?;
        task.status("Pre-download complete");
    } else {
        if matches!(transfer.mode, Mode::Update) {
            // Remove obsolete publisher files only when they still match the old manifest.
            for (key, previous) in source {
                if !target.contains_key(&key) {
                    let path = safe_path(dir, &previous.asset.name)?;
                    if file_matches(task, &path, &previous.asset)? {
                        fs::remove_file(path)?;
                    }
                }
            }
        }
        let repaired = counts.into_iter().filter(|changed| *changed).count();
        if matches!(transfer.mode, Mode::Verify) {
            task.status(if repaired == 0 {
                "All files are intact".into()
            } else {
                format!("Repaired {repaired} files")
            });
        }
        let _ = fs::remove_file(release.ready_marker(dir, voices));
        clean_staging(dir);
    }
    transfer.progress.lock().unwrap().report(true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn asset(name: &str, parts: &[&str]) -> Asset {
        let mut offset = 0;
        let chunks = parts
            .iter()
            .map(|part| {
                let size = part.len() as u64;
                let chunk = Chunk {
                    name: "test_chunk".into(),
                    checksum: md5_str(part),
                    offset,
                    compressed_size: size,
                    size,
                };
                offset += size;
                chunk
            })
            .collect();
        Asset {
            name: name.into(),
            chunks,
            kind: 0,
            size: offset,
            checksum: md5_str(&parts.concat()),
        }
    }

    #[test]
    fn predownload_resumes_with_verified_chunks_and_applies_atomically() {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "asahiro-sophon-test-{}-{timestamp}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        let stage = staging_dir(&dir);
        fs::create_dir_all(&stage).unwrap();
        let _lock = lock(&dir).unwrap();
        assert!(lock(&dir).is_err());
        let target = asset("data.bin", &["stay", "move", "new!"]);
        let previous = asset("data.bin", &["move", "stay", "old."]);
        let temp = stage.join(md5_str(&format!("{}/{}", target.name, target.checksum)));
        // A prior download saved a valid new chunk and damaged one that the install can supply.
        fs::write(&temp, b"bad!xxxxnew!").unwrap();
        let dest = dir.join(&target.name);
        fs::write(&dest, b"movestayold.").unwrap();
        let no_network = DownloadInfo {
            url_prefix: String::new(),
            url_suffix: String::new(),
            compression: 0,
            encryption: 0,
        };
        let planned = PlannedAsset {
            asset: target,
            download: &no_network,
        };
        let http = agent();
        let task = Task::new(
            Arc::new(|_| {}),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let staged = Transfer {
            task: &task,
            http: &http,
            dir: &dir,
            stage,
            progress: Mutex::new(TransferProgress::new(&task, 12)),
            mode: Mode::Predownload,
        };

        assert!(staged.sync_file(&planned, Some(&previous)).unwrap());
        assert_eq!(fs::read(&temp).unwrap(), b"staymovenew!");
        assert_eq!(fs::read(&dest).unwrap(), b"movestayold.");
        assert_eq!(staged.progress.lock().unwrap().downloaded, 0);

        let applying = Transfer {
            mode: Mode::Update,
            ..staged
        };
        assert!(applying.sync_file(&planned, None).unwrap());
        assert_eq!(fs::read(&dest).unwrap(), b"staymovenew!");
        assert!(!temp.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn progress_counts_payload_separately_from_processed_files() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let task = Task::new(
            Arc::new({
                let events = events.clone();
                move |event| events.lock().unwrap().push(event)
            }),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let mut progress = TransferProgress::new(&task, 8192);
        progress.advance(4096);
        progress.download(1024);
        progress.advance(4096);
        progress.report(true);

        let events = events.lock().unwrap();
        assert_eq!(events[0]["fraction"], 0.5);
        assert_eq!(events[0]["detail"], "Sophon  0 B downloaded");
        assert_eq!(events.last().unwrap()["fraction"], 1.0);
        assert_eq!(
            events.last().unwrap()["detail"],
            "Sophon  1.0 KB downloaded"
        );
    }

    #[test]
    fn rejects_manifest_paths_and_chunks_that_cannot_form_a_file() {
        assert!(asset("../outside", &["data"]).validate().is_err());
        assert!(asset("C:\\outside", &["data"]).validate().is_err());
        assert!(asset("Config.ini", &["data"]).validate().is_err());
        let mut overlapping = asset("data.bin", &["one", "two"]);
        overlapping.chunks[1].offset = 1;
        assert!(overlapping.validate().is_err());
        assert!(asset("game/data.bin", &["one", "two"]).validate().is_ok());
    }
}
