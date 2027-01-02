//! Run the published VIrage package and keep its results in the launcher folder.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{
    config::{self, Config, GAME_EXE},
    settings::{self, DEFAULT, SETTINGS, Values},
    transfer::download_error,
};

/// The launcher drives this major version's command line and reads its reports.
const MAJOR: u64 = 1;
const RELEASE_API: &str = "https://api.github.com/repos/VIrage-bench/VIrage/releases/latest";
const RELEASE_BASE: &str = "https://github.com/VIrage-bench/VIrage/releases/download/";
const RELEASE_REDIRECT: &str = "https://release-assets.githubusercontent.com/github-production-release-asset/1479997384/";

fn package_name(version: &str) -> String {
    format!("virage-v{version}-win-x64")
}

fn package_url(version: &str) -> String {
    format!("{RELEASE_BASE}v{version}/{}.zip", package_name(version))
}

fn checksums_url(version: &str) -> String {
    format!("{RELEASE_BASE}v{version}/SHA256SUMS")
}

/// GitHub serves release files from here, under the number of VIrage's repository.
fn package_redirect(url: &str) -> bool {
    url.starts_with(RELEASE_REDIRECT)
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let raw = text.strip_prefix('v').unwrap_or(text);
    let mut parts = raw.split('.');
    let parse = |part: Option<&str>| {
        let part = part?;
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<u64>().ok())?
    };
    let version = (parse(parts.next())?, parse(parts.next())?, parse(parts.next())?);
    parts.next().is_none().then_some(version)
}

fn format_version((major, minor, patch): (u64, u64, u64)) -> String {
    format!("{major}.{minor}.{patch}")
}

fn installed_version_from_dir(name: &OsStr) -> Option<((u64, u64, u64), String)> {
    let text = name.to_str()?;
    let inner = text.strip_prefix("virage-v")?.strip_suffix("-win-x64")?;
    let parsed = parse_version(inner)?;
    (format_version(parsed) == inner).then(|| (parsed, inner.to_owned()))
}

fn parse_sha256_line(checksums: &str, filename: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let name = fields.next()?.trim_start_matches('*');
        if fields.next().is_some()
            || name != filename
            || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        Some(hash.to_ascii_lowercase())
    })
}

#[derive(Debug, PartialEq)]
struct ReleaseAssetInfo {
    version: String,
    parsed: (u64, u64, u64),
    size_bytes: u64,
}

fn parse_latest_release(body: &[u8]) -> Result<ReleaseAssetInfo> {
    #[derive(Deserialize)]
    struct Asset {
        name: String,
        size: u64,
    }
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        prerelease: bool,
        #[serde(default)]
        assets: Vec<Asset>,
    }
    let release: Release = serde_json::from_slice(body).context("Reading VIrage release info")?;
    ensure!(
        !release.draft && !release.prerelease,
        "No stable VIrage release was found"
    );
    let parsed = parse_version(&release.tag_name).context("Unexpected VIrage release version")?;
    ensure!(
        parsed.0 == MAJOR,
        "The newest VIrage needs a newer launcher. Update Vodka Continued first."
    );
    let version = format_version(parsed);
    let archive = format!("{}.zip", package_name(&version));
    let zip = release
        .assets
        .iter()
        .find(|asset| asset.name == archive)
        .context("The latest VIrage release has no Windows package")?;
    ensure!(
        release.assets.iter().any(|asset| asset.name == "SHA256SUMS"),
        "The latest VIrage release is missing SHA256SUMS"
    );
    Ok(ReleaseAssetInfo {
        version,
        parsed,
        size_bytes: zip.size,
    })
}

#[test]
fn benchmark_package_only_accepts_virages_own_release_files() {
    let target = "https://release-assets.githubusercontent.com/github-production-release-asset/1479997384/3ee18721?sig=x";
    assert!(package_redirect(target));
    for other in [
        target.replace("https:", "http:"),
        target.replace(".com/", ".com.example.org/"),
        target.replace("1479997384", "1479997385"),
        target.replace("release-assets.", "user@release-assets."),
    ] {
        assert!(!package_redirect(&other), "{other}");
    }
    assert!(package_url("1.1.2").ends_with("/v1.1.2/virage-v1.1.2-win-x64.zip"));
    assert!(checksums_url("1.1.2").ends_with("/v1.1.2/SHA256SUMS"));
}
const DISTURBED: &str = "Benchmark was disturbed by background load or window focus loss.";
const DOWNLOAD_LIMIT: u64 = 256 * 1024 * 1024;
pub const TRACKS: &[&str] = &[
    "virage-reference",
    "atlantic",
    "atlantic-day-night",
    "abismo-key-road",
    "vice-city-downtown-1",
    "atlantic-coast",
    "port-gellhorn-road",
    "jason-house",
    "fast-drive",
    "emerald-spring",
];
/// Settings shown with each run, read from the run's settings and environment.
const SNAPSHOT: &[&str] = &[
    "resolution",
    "upscaler",
    "upscaler_mode",
    "texture_detail",
    "frame_generation",
    "frame_rate",
    "frame_pacing",
    "reflex",
    "frame_generator",
    "ray_reconstruction",
    "neural_rendering",
    "frame_warp",
    "hdr",
];

#[derive(Default)]
pub struct Control {
    pub active: AtomicBool,
    pub downloading: AtomicBool,
    cancel: Mutex<CancellationToken>,
    /// Folder name of the run VIrage started last.
    run: Mutex<Option<OsString>>,
}

impl Control {
    pub fn reset(&self) -> CancellationToken {
        let token = CancellationToken::new();
        *self.cancel.lock().unwrap_or_else(|e| e.into_inner()) = token.clone();
        token
    }

    pub fn stop(&self) {
        self.cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel();
    }

    #[cfg(any(windows, test))]
    fn start_run(&self, dir: &Path) {
        *self.run.lock().unwrap_or_else(|e| e.into_inner()) =
            dir.file_name().map(OsStr::to_owned);
    }

    fn is_flying(&self, dir: &Path) -> bool {
        self.active.load(Ordering::Acquire)
            && self.run.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == dir.file_name()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    track: String,
    repeats: u8,
    warmup: bool,
    uncapped: bool,
    variants: Vec<Variant>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Variant {
    resolution: String,
    profile: String,
    upscaler: String,
    upscaler_mode: String,
    texture_detail: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    batch: String,
    variant: usize,
    repeat: u8,
    warmup: bool,
    warmed: bool,
    started: u64,
    duration: Option<u64>,
    track: String,
    status: String,
    message: Option<String>,
    settings: Values,
    vodka: String,
    virage: String,
    adapter: Option<String>,
    /// The whole run's figures, worked out once at its end ([`totals`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    totals: Option<Summary>,
}

/// VIrage 1.0 names the figures of a pass differently.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Summary {
    #[serde(alias = "avg_fps")]
    fps_mean: f64,
    #[serde(alias = "p95_ms")]
    frametime_p95_ms: f64,
    #[serde(alias = "p99_ms")]
    frametime_p99_ms: f64,
}

/// VIrage 1.0 gives the mean of the whole run only.
#[derive(Deserialize)]
struct Whole {
    fps_mean: Option<f64>,
    frametime_p95_ms: Option<f64>,
    frametime_p99_ms: Option<f64>,
}

impl Whole {
    fn complete(&self) -> Option<Summary> {
        Some(Summary {
            fps_mean: self.fps_mean?,
            frametime_p95_ms: self.frametime_p95_ms?,
            frametime_p99_ms: self.frametime_p99_ms?,
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Pass {
    name: String,
    summary: Option<Summary>,
    /// VIrage 1.0: the pass's own document in the run. Its frames are beside it.
    #[serde(default, skip_serializing)]
    document: Option<String>,
}

#[derive(Deserialize)]
struct Track {
    sha256: String,
}

#[derive(Deserialize)]
struct Outcome {
    status: String,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct Report {
    track: Option<Track>,
    summary: Option<Whole>,
    #[serde(default)]
    passes: Vec<Pass>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    id: String,
    #[serde(flatten)]
    meta: Metadata,
    track_hash: Option<String>,
    summary: Option<Summary>,
    passes: Vec<Pass>,
    vram: Option<Vram>,
    busy: Vec<Busy>,
}

/// A program that took the PC's processor while a run waited for a quiet PC or flew, with its
/// mean share of the whole processor in percent.
#[derive(Serialize)]
struct Busy {
    name: String,
    percent: u32,
}

/// One look at the load, from VIrage's `load.jsonl`.
#[derive(Deserialize)]
struct Load {
    #[serde(default)]
    overloaded: bool,
    #[serde(default)]
    top_cpu: Vec<Process>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Process {
    name: String,
    /// Of one logical processor, as Windows counts it.
    percent_processor_time: f64,
}

/// The game's video memory in a run, in MiB, from the core's own record.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Vram {
    peak_mb: u32,
    median_mb: u32,
    budget_mb: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    active: bool,
    cache_ready: bool,
    /// When a start of the game last finished compiling Native's shaders for this build.
    native_ready: Option<u64>,
    virage_installed: bool,
    downloading: bool,
    virage_version: Option<String>,
    runs: Vec<Entry>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VirageUpdate {
    pub installed_version: Option<String>,
    pub latest_version: String,
    pub size_bytes: u64,
    pub update_available: bool,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn directories(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_metadata(dir: &Path, meta: &Metadata) -> Result<()> {
    let mut json = serde_json::to_vec_pretty(meta)?;
    json.push(b'\n');
    settings::atomic_write(&dir.join("vodka.json"), &json)
}

fn report<T: serde::de::DeserializeOwned>(dir: &Path) -> Option<T> {
    directories(dir)
        .into_iter()
        .find_map(|path| read_json(&path.join("run.json")))
}

/// The figures of a whole run of VIrage 1.0: its mean, and the slow frames of all
/// passes together, as earlier versions gave them. The percentiles are VIrage's own
/// (nearest rank).
fn totals(dir: &Path) -> Option<Summary> {
    directories(dir).into_iter().find_map(|run| {
        let report: Report = read_json(&run.join("run.json"))?;
        let whole = report.summary?;
        if let Some(summary) = whole.complete() {
            return Some(summary);
        }
        let mut frames = Vec::new();
        for pass in &report.passes {
            let document = Path::new(pass.document.as_deref()?);
            // Written by VIrage, but read from disk: stay in the run's folder.
            if !document.components().all(|part| matches!(part, std::path::Component::Normal(_))) {
                return None;
            }
            frame_times(&run.join(document).with_extension("csv"), &mut frames)?;
        }
        frames.sort_unstable_by(f64::total_cmp);
        let at = |share: f64| frames.get((frames.len().checked_sub(1)? as f64 * share).round() as usize).copied();
        Some(Summary { fps_mean: whole.fps_mean?, frametime_p95_ms: at(0.95)?, frametime_p99_ms: at(0.99)? })
    })
}

/// Adds the `dt_ms` column of a pass's frames.
fn frame_times(path: &Path, frames: &mut Vec<f64>) -> Option<()> {
    let text = fs::read_to_string(path).ok()?;
    let mut rows = text.lines().filter(|line| !line.starts_with('#'));
    let column = rows.next()?.split(',').position(|name| name == "dt_ms")?;
    for row in rows {
        frames.push(row.split(',').nth(column)?.parse().ok().filter(|ms: &f64| ms.is_finite())?);
    }
    Some(())
}

fn vram(dir: &Path) -> Option<Vram> {
    directories(dir).into_iter().find_map(|run| {
        let seen = settings::load_vram_observed(&run.join("data"))?;
        Some(Vram {
            peak_mb: seen.peak_used_mb,
            median_mb: seen.median_used_mb,
            budget_mb: seen.median_budget_mb,
        })
    })
}

/// The busiest programs over the looks at which the PC was too busy for the benchmark.
fn busy(dir: &Path, processors: usize) -> Vec<Busy> {
    let mut looks = 0u32;
    let mut sums = std::collections::BTreeMap::<String, f64>::new();
    for run in directories(dir) {
        let Ok(file) = File::open(run.join("load.jsonl")) else {
            continue;
        };
        let lines = std::io::BufRead::lines(std::io::BufReader::new(file));
        for line in lines.map_while(std::result::Result::ok) {
            let Ok(load) = serde_json::from_str::<Load>(&line) else {
                continue;
            };
            if !load.overloaded {
                continue;
            }
            looks += 1;
            for process in load.top_cpu {
                // Windows numbers the further processes of one program: "chrome#4".
                let name = process.name.split('#').next().unwrap_or_default();
                // This one answers VIrage's own questions about the load.
                if !name.is_empty() && !name.eq_ignore_ascii_case("WmiPrvSE") {
                    *sums.entry(name.to_owned()).or_default() += process.percent_processor_time;
                }
            }
        }
    }
    let mut busy: Vec<_> = sums
        .into_iter()
        .map(|(name, sum)| Busy {
            name,
            percent: (sum / f64::from(looks.max(1)) / processors.max(1) as f64).round() as u32,
        })
        .filter(|busy| busy.percent != 0)
        .collect();
    busy.sort_by(|a, b| b.percent.cmp(&a.percent));
    busy.truncate(4);
    busy
}

/// When Native's start of the game last had every shader compiled for the build in use, in milliseconds.
///
/// Prepare Shaders only translates the shaders: the graphics driver compiles them when the game starts, and a
/// benchmark skips that. Native writes a `ready-*.bin` once nothing is missing, so one that is newer than the
/// program and its shaders says that a start got that far.
fn native_ready(cache_dir: &Path) -> Option<u64> {
    use std::io::Read as _;

    if !cache_dir.is_absolute() {
        return None;
    }
    let root = cache_dir.join("native");
    let current = fs::read_to_string(root.join("current")).ok()?;
    let generation = root.join(current.lines().next()?);
    let changed = |path: PathBuf| fs::metadata(path).ok()?.modified().ok();
    let build = changed(generation.join("larp.exe"))?.max(changed(generation.join("render.pack"))?);
    fs::read_dir(root.join("cache/pipelines/pc"))
        .ok()?
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| name.starts_with("ready-") && name.ends_with(".bin"))
        })
        .filter_map(|entry| {
            let mut tag = [0; 8];
            fs::File::open(entry.path()).ok()?.read_exact(&mut tag).ok()?;
            // Native's own two versions of the record.
            let said = tag == *b"HPCDONE4" || tag == *b"HPCDONE2";
            entry.metadata().ok()?.modified().ok().filter(|time| said && *time >= build)
        })
        .max()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since| since.as_millis() as u64)
}

// Translation keys and driver blob names use a two-digit hex shard.
// This only detects existing work, not coverage for any particular settings.
fn cache_ready(root: &Path) -> bool {
    fn hex(name: &OsStr, len: usize) -> bool {
        name.to_str()
            .is_some_and(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    if !root.is_absolute() {
        return false;
    }
    for (folder, len) in [("shaders", 64), ("pipelines/blobs", 32)] {
        for shard in directories(&root.join(folder)) {
            if !shard.file_name().is_some_and(|name| hex(name, 2)) {
                continue;
            }
            let Ok(files) = fs::read_dir(shard) else {
                continue;
            };
            if files.flatten().any(|entry| {
                hex(&entry.file_name(), len - 2)
                    && entry.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
            }) {
                return true;
            }
        }
    }
    false
}

pub fn overview(base: &Path, control: &Control, cache_dir: &Path) -> Overview {
    let active = control.active.load(Ordering::Acquire);
    let processors = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let mut runs: Vec<_> = directories(&base.join("benchmarks"))
        .into_iter()
        .filter_map(|path| {
            let mut meta: Metadata = read_json(&path.join("vodka.json"))?;
            // VIrage replaces run.json while it flies, and Windows refuses that while the file is
            // open here: the run would end with "Access is denied". Its results wait for its end.
            let running = meta.status == "running" && control.is_flying(&path);
            let saved = if running {
                None
            } else {
                report::<Report>(&path)
            };
            // Any other run still marked as running was cut short.
            if !running && meta.status == "running" {
                meta.status = "interrupted".to_owned();
            }
            let id = path.file_name()?.to_str()?.to_owned();
            let (track_hash, summary, passes) = saved.map_or((None, None, Vec::new()), |report| {
                (
                    report.track.map(|track| track.sha256),
                    report.summary.and_then(|whole| whole.complete()).or_else(|| meta.totals.clone()),
                    report.passes,
                )
            });
            let busy = if matches!(meta.status.as_str(), "failed" | "contaminated") {
                busy(&path, processors)
            } else {
                Vec::new()
            };
            Some(Entry {
                id,
                busy,
                meta,
                track_hash,
                summary,
                passes,
                vram: if running { None } else { vram(&path) },
            })
        })
        .collect();
    runs.sort_by(|a, b| (&b.meta.started, &b.id).cmp(&(&a.meta.started, &a.id)));
    let installed = installed_package(base);
    Overview {
        active,
        // Active runs poll history. Avoid scanning the cache during measurements.
        cache_ready: !active && cache_ready(cache_dir),
        native_ready: native_ready(cache_dir),
        virage_installed: installed.is_some(),
        downloading: control.downloading.load(Ordering::Acquire),
        virage_version: installed.map(|(version, _)| version),
        runs,
    }
}

pub fn run_directory(base: &Path, id: &str) -> Result<PathBuf> {
    let mut parts = Path::new(id).components();
    ensure!(
        matches!(parts.next(), Some(std::path::Component::Normal(name)) if name == id)
            && parts.next().is_none()
            && !id.contains(['/', '\\', ':'])
            && !id.ends_with([' ', '.']),
        "Invalid benchmark run ID"
    );
    let history = base.join("benchmarks");
    let dir = history.join(id);
    for path in [&history, &dir] {
        ensure!(
            crate::mods::metadata(path)?.is_some_and(|m| m.is_dir()),
            "Missing benchmark run"
        );
    }
    ensure!(
        crate::mods::metadata(&dir.join("vodka.json"))?.is_some_and(|m| m.is_file()),
        "Missing benchmark metadata"
    );
    Ok(dir)
}

pub fn delete_run(base: &Path, id: &str, control: &Control) -> Result<()> {
    ensure!(
        !control.active.load(Ordering::Acquire),
        "A benchmark is already running"
    );
    fs::remove_dir_all(run_directory(base, id)?)?;
    Ok(())
}

fn complete(dir: &Path) -> bool {
    dir.join("virage.exe").is_file()
        && dir.join("tools/virage.dll").is_file()
        && dir.join("tools/VIrage-App.exe").is_file()
        && dir.join("manifest.json").is_file()
}

fn installed_package(base: &Path) -> Option<(String, PathBuf)> {
    directories(&base.join("benchmark-tools"))
        .into_iter()
        .filter_map(|dir| {
            let (parsed, version) = installed_version_from_dir(dir.file_name()?)?;
            complete(&dir).then_some((parsed, version, dir))
        })
        .max_by_key(|(parsed, _, _)| *parsed)
        .map(|(_, version, dir)| (version, dir))
}

fn require_installed(base: &Path) -> Result<(String, PathBuf)> {
    installed_package(base)
        .context("VIrage is not installed. Install it on the Benchmark page first.")
}

fn release_client() -> Result<reqwest::Client> {
    let user_agent = format!("VODKA-Launcher/{}", crate::updater::CURRENT_VERSION);
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if matches!(attempt.previous(), [original] if original.as_str().starts_with(RELEASE_BASE))
                && package_redirect(attempt.url().as_str())
            {
                attempt.follow()
            } else {
                attempt.error("Unexpected VIrage package redirect")
            }
        }))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(900))
        .user_agent(user_agent)
        .build()
        .context("Preparing VIrage download client")
}

fn read_limited(
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    limit: u64,
    label: &str,
) -> Result<Option<Vec<u8>>> {
    let failed = |error: reqwest::Error| download_error(label, &error);
    let transfer = async {
        let mut response = request.send().await
            .and_then(reqwest::Response::error_for_status).map_err(failed)?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            ensure!(
                body.len() as u64 + chunk.len() as u64 <= limit,
                "{label} is too large"
            );
            body.extend_from_slice(&chunk);
        }
        Ok::<_, anyhow::Error>(Some(body))
    };
    let result = tauri::async_runtime::block_on(cancel.run_until_cancelled(transfer));
    if cancel.is_cancelled() {
        return Ok(None);
    }
    result.unwrap_or(Ok(None))
}

fn fetch_latest_release(
    client: &reqwest::Client,
    cancel: &CancellationToken,
) -> Result<Option<ReleaseAssetInfo>> {
    let Some(body) = read_limited(
        client.get(RELEASE_API).header("Accept", "application/vnd.github+json"),
        cancel,
        1024 * 1024,
        "release metadata",
    )? else {
        return Ok(None);
    };
    parse_latest_release(&body).map(Some)
}

pub fn check_update(base: &Path) -> Result<VirageUpdate> {
    let client = release_client()?;
    let cancel = CancellationToken::new();
    let latest = fetch_latest_release(&client, &cancel)?
        .context("VIrage update check was cancelled")?;
    let installed_version = installed_package(base).map(|(version, _)| version);
    let update_available = installed_version
        .as_deref()
        .and_then(parse_version)
        .is_some_and(|current| latest.parsed > current);
    Ok(VirageUpdate {
        installed_version,
        latest_version: latest.version,
        size_bytes: latest.size_bytes,
        update_available,
    })
}

pub fn install_latest(
    base: &Path,
    expected_version: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let client = release_client()?;
    let Some(latest) = fetch_latest_release(&client, cancel)? else {
        return Ok(None);
    };
    if let Some(expected) = expected_version {
        ensure!(
            expected == latest.version,
            "The VIrage release changed. Check for updates again."
        );
    }
    let tools = base.join("benchmark-tools");
    let package = package_name(&latest.version);
    let target = tools.join(&package);
    if complete(&target) {
        remove_other_versions(&tools, &package);
        return Ok(Some(latest.version));
    }
    ensure!(
        installed_package(base).is_none_or(|(version, _)| parse_version(&version) < Some(latest.parsed)),
        "The VIrage release changed. Check for updates again."
    );
    let sums_url = checksums_url(&latest.version);
    let Some(sums_bytes) = read_limited(client.get(&sums_url), cancel, 64 * 1024, "SHA256SUMS")?
    else {
        return Ok(None);
    };
    let archive_name = format!("{package}.zip");
    let sums_text = std::str::from_utf8(&sums_bytes).context("Reading VIrage SHA256SUMS")?;
    let expected_sha256 = parse_sha256_line(sums_text, &archive_name)
        .with_context(|| format!("VIrage SHA256SUMS does not list {archive_name}"))?;
    fs::create_dir_all(&tools)?;
    let url = package_url(&latest.version);
    let Some(archive) = download(client.get(&url), cancel, &tools, &package, &expected_sha256)? else {
        return Ok(None);
    };
    Ok(unpack(&tools, &package, archive, cancel)?.then_some(latest.version))
}

/// Unpacks a checked archive beside the installed version, which stays until the
/// new one is complete and in place. False when cancelled.
fn unpack(tools: &Path, package: &str, archive: File, cancel: &CancellationToken) -> Result<bool> {
    let staging = tempfile::tempdir_in(tools)?;
    zip::ZipArchive::new(archive)?.extract(staging.path())?;
    let unpacked = staging.path().join(package);
    ensure!(complete(&unpacked), "The VIrage archive is incomplete");
    if cancel.is_cancelled() {
        return Ok(false);
    }
    let target = tools.join(package);
    if target.exists() {
        discard(tools, &target)?;
    }
    fs::rename(unpacked, &target)?;
    remove_other_versions(tools, package);
    Ok(true)
}

/// Moves a version aside before deleting it. Windows refuses the move while one
/// of its programs runs, so a version in use stays whole.
fn discard(tools: &Path, dir: &Path) -> Result<()> {
    let trash = tempfile::tempdir_in(tools)?;
    fs::rename(dir, trash.path().join("virage"))
        .map_err(|_| anyhow::anyhow!("VIrage is in use. Close it and try again."))
}

fn remove_other_versions(tools: &Path, keep: &str) {
    for dir in directories(tools) {
        let Some(name) = dir.file_name() else {
            continue;
        };
        if name != keep && installed_version_from_dir(name).is_some() {
            // An old version in use goes with the next update or removal.
            let _ = discard(tools, &dir);
        }
    }
}

pub fn remove(base: &Path, control: &Control) -> Result<()> {
    ensure!(
        !control.active.load(Ordering::Acquire),
        "A benchmark is already running"
    );
    let tools = base.join("benchmark-tools");
    for dir in directories(&tools) {
        if dir.file_name().and_then(installed_version_from_dir).is_some() {
            discard(&tools, &dir)?;
        }
    }
    Ok(())
}

fn download(
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    tools: &Path,
    package: &str,
    expected_sha256: &str,
) -> Result<Option<File>> {
    // As in runtime installation, dropping the transfer interrupts both a
    // stalled send and a stalled body read, and discards the partial file.
    let failed = |error: reqwest::Error| download_error("VIrage", &error);
    let transfer = async {
        let mut response = request.send().await
            .and_then(reqwest::Response::error_for_status).map_err(failed)?;
        let mut archive = tempfile::tempfile_in(tools)?;
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            bytes += chunk.len() as u64;
            ensure!(bytes <= DOWNLOAD_LIMIT, "The VIrage archive is too large");
            hash.update(&chunk);
            archive.write_all(&chunk)?;
        }
        let actual = format!("{:x}", hash.finalize());
        ensure!(
            actual.eq_ignore_ascii_case(expected_sha256),
            "SHA-256 mismatch for {package}. Expected {expected_sha256}, received {actual}"
        );
        archive.seek(SeekFrom::Start(0))?;
        Ok::<_, anyhow::Error>(Some(archive))
    };
    let result = tauri::async_runtime::block_on(cancel.run_until_cancelled(transfer));
    if cancel.is_cancelled() {
        return Ok(None);
    }
    result.unwrap_or(Ok(None))
}

/// The run's configuration and the title settings it changes.
fn variant_config(
    base: &Config,
    variant: Option<&Variant>,
    uncapped: bool,
) -> Result<(Config, Values)> {
    let mut config = base.clone();
    // Measure rendered frames only: generated frames would inflate the result.
    let mut changes = Values::from([("frame_generation".to_owned(), "off".to_owned())]);
    if uncapped {
        config.launch.vsync = false;
        changes.insert("frame_pacing".into(), "off".into());
        changes.insert("frame_rate".into(), "unlimited".into());
        if config.launch.renderer == "native" {
            changes.insert("live_vsync".into(), "off".into());
        }
    }
    if let Some(variant) = variant {
        if variant.resolution != "current" {
            config.launch.resolution = variant.resolution.clone();
        }
        match variant.profile.as_str() {
            "current" => (),
            "series-s" | "series-x" => config.launch.console = variant.profile.clone(),
            _ => anyhow::bail!("Unknown benchmark profile"),
        }
        for (key, value) in [
            ("upscaler", &variant.upscaler),
            ("upscaler_mode", &variant.upscaler_mode),
            ("texture_detail", &variant.texture_detail),
        ] {
            if value != "current" {
                changes.insert(key.to_owned(), value.clone());
            }
        }
    }
    config.validate()?;
    Ok((config, changes))
}

fn env_name(key: &str) -> Option<&'static str> {
    SETTINGS
        .iter()
        .find(|setting| setting.key == key)
        .and_then(|setting| setting.env)
}

/// What the core reads from a setting's launch variable.
fn launch_value(key: &str, value: &str) -> String {
    match key {
        // A numeric cap, 1 to 1000.
        "frame_rate" if value == "unlimited" => "1000".into(),
        // The render scale, not the mode's name.
        "upscaler_mode" => SETTINGS
            .iter()
            .find(|setting| setting.key == key)
            .and_then(|setting| setting.choices.iter().find(|choice| choice.text == value))
            .map_or_else(|| value.to_owned(), |choice| choice.value.to_string()),
        _ => value.to_owned(),
    }
}

fn env_value<'a>(command: &'a Command, name: &str) -> Option<&'a str> {
    command
        .get_envs()
        .find(|(var, _)| var.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value)
        .and_then(OsStr::to_str)
}

// Native keeps this live option outside the launcher's settings catalog.
// Match its last valid choice, including numeric intervals and a reset.
fn native_interval(ini: &str) -> &'static str {
    let choices = ["off", "on", "half", "third", "quarter"];
    settings::entries(ini)
        .filter(|(key, _)| *key == "live_vsync")
        .filter_map(|(_, value)| {
            if value.eq_ignore_ascii_case(DEFAULT) {
                return Some("off");
            }
            let number = value.parse::<f64>().ok();
            choices.iter().enumerate().find_map(|(i, &name)| {
                (value.eq_ignore_ascii_case(name)
                    || number.is_some_and(|n| (n - i as f64).abs() < 1e-4))
                .then_some(name)
            })
        })
        .last()
        .unwrap_or("off")
}

/// Copy Play's environment onto the runner, apply the run's settings through
/// their launch variables and return what the run measures.
fn settings_for_run(
    runner: &mut Command,
    play: &Command,
    config: &Config,
    values: &Values,
    overrides: &Values,
) -> Values {
    for (name, value) in play.get_envs() {
        if let Some(value) = value {
            runner.env(name, value);
        } else {
            runner.env_remove(name);
        }
    }
    // Play can request XeSS generation separately from the common multiplier.
    runner.env("LARP_XESS_FG", "0");
    let mut snapshot = Values::from([("profile".into(), config.launch.console.clone())]);
    snapshot.insert("renderer".into(), config.launch.renderer.clone());
    let vsync = if overrides.contains_key("live_vsync") {
        runner.env("LARP_VSYNC", "0");
        "off"
    } else if config.launch.vsync {
        "on"
    } else if config.launch.renderer == "native" {
        values.get("live_vsync").map_or("off", String::as_str)
    } else {
        "off"
    };
    snapshot.insert("vsync".into(), vsync.into());
    for &key in SNAPSHOT {
        let name = env_name(key);
        let mut effective = name
            .and_then(|name| env_value(play, name))
            .or_else(|| values.get(key).map(String::as_str))
            .unwrap_or(DEFAULT)
            .to_owned();
        if let Some(value) = overrides.get(key) {
            effective.clone_from(value);
            if let Some(name) = name {
                runner.env_remove(name);
                if value != DEFAULT {
                    runner.env(name, launch_value(key, value));
                }
            }
        }
        snapshot.insert(key.to_owned(), effective);
    }
    snapshot.insert("dlss_preset".into(), config.launch.dlss_preset.clone());
    snapshot.insert("fg_preset".into(), config.launch.fg_preset.clone());
    snapshot.insert("rr_preset".into(), config.launch.rr_preset.clone());
    snapshot
}

/// Play's core arguments between `--execute` and the title's own arguments.
fn port_args(play: &Command) -> Vec<String> {
    play.get_args()
        .filter_map(OsStr::to_str)
        .skip_while(|arg| *arg != "--execute")
        .skip(1)
        .take_while(|arg| *arg != "--")
        .map(|arg| format!("--arg={arg}"))
        .collect()
}

#[cfg(windows)]
fn supervise(mut command: Command, cancel: &CancellationToken) -> Result<()> {
    use std::{
        mem::size_of_val,
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
    };
    use windows::Win32::{
        Foundation::HANDLE,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
            },
        },
    };
    // Keep the whole process tree together: the runner, the core and the game.
    let handle = unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) }?;
    let job = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )?;
    }
    // The packaged runner starts a second process: assign the first before it can.
    command.creation_flags(CREATE_NO_WINDOW.0 | CREATE_SUSPENDED.0);
    let mut child = command.spawn().context("Starting VIrage")?;
    if let Err(error) = unsafe { AssignProcessToJobObject(handle, HANDLE(child.as_raw_handle())) } {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error).context("Supervising the VIrage process tree");
    }
    let threads = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }?;
    let _threads = unsafe { OwnedHandle::from_raw_handle(threads.0) };
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    unsafe { Thread32First(threads, &mut entry) }?;
    while entry.th32OwnerProcessID != child.id() {
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        unsafe { Thread32Next(threads, &mut entry) }.context("Finding VIrage's initial thread")?;
    }
    let initial = unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID) }?;
    let _initial = unsafe { OwnedHandle::from_raw_handle(initial.0) };
    let resumed = unsafe { ResumeThread(initial) };
    ensure!(
        resumed != u32::MAX,
        "Resuming VIrage: {}",
        std::io::Error::last_os_error()
    );
    loop {
        if cancel.is_cancelled() {
            drop(job);
            child.wait()?;
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "VIrage failed ({status})");
            return Ok(());
        }
        thread::sleep(Duration::from_millis(150));
    }
}

#[cfg(windows)]
fn execute_run(
    runner: Command,
    control: &Control,
    cancel: &CancellationToken,
    dir: &Path,
    meta: &mut Metadata,
) -> Result<()> {
    control.start_run(dir);
    write_metadata(dir, meta)?;
    let result = supervise(runner, cancel);
    // Preflight failures can have a reason without complete track or pass data.
    let saved = report::<Outcome>(dir);
    meta.duration = Some(now().saturating_sub(meta.started));
    if cancel.is_cancelled() {
        meta.status = "cancelled".into();
    } else if let Err(error) = &result {
        meta.status = if saved.as_ref().is_some_and(|r| r.status == "contaminated") {
            "contaminated"
        } else {
            "failed"
        }
        .into();
        let reason = saved.as_ref().and_then(|r| r.reason.as_deref());
        meta.message = match reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(reason) => Some(format!("{reason} ({error:#})")),
            None if meta.status == "contaminated" => None,
            None if saved.is_none() => Some(format!(
                "{error:#}. Open the run folder to inspect runner-errors.log."
            )),
            None => Some(format!("{error:#}")),
        };
    } else if let Some(report) = saved {
        meta.status = match report.status.as_str() {
            "complete" | "contaminated" | "cancelled" => report.status,
            _ => "failed".into(),
        };
        meta.message = report.reason.filter(|s| !s.trim().is_empty());
    } else {
        meta.status = "failed".into();
        meta.message = Some(
            "VIrage produced no report. Open the run folder to inspect runner-errors.log.".into(),
        );
    }
    if meta.status == "contaminated" && meta.message.is_none() {
        meta.message = Some(DISTURBED.into());
    }
    meta.totals = totals(dir);
    write_metadata(dir, meta)?;
    if meta.status == "cancelled" {
        return Ok(());
    }
    // A clean process exit cannot make a contaminated run usable for the series.
    if result.is_err() || matches!(meta.status.as_str(), "failed" | "contaminated") {
        anyhow::bail!("{}", meta.message.as_deref().unwrap_or("VIrage run failed"));
    }
    Ok(())
}

/// Normal is the program under test. Hosted Native selects and locks its
/// prepared executable before handing that program to the same VIrage runner.
#[cfg(windows)]
fn benchmark_runner(
    play: &Command,
    native: bool,
    package: &Path,
    track: &Path,
    settings: &Path,
    dir: &Path,
) -> Result<Command> {
    if native {
        ensure!(
            env_value(play, "LARP_NO_MODS").is_none_or(|v| v.trim() != "1"),
            "VIrage needs its benchmark mod. Native mods are disabled."
        );
        let mut runner = Command::new(play.get_program());
        runner.args(play.get_args())
            .arg("--virage").arg(package).arg(track).arg(settings).arg(dir);
        Ok(runner)
    } else {
        Ok(Command::new(package.join("virage.exe")))
    }
}

#[cfg(windows)]
pub fn run(
    base: &Path,
    config: &Config,
    request: &Request,
    control: &Control,
    cancel: &CancellationToken,
) -> Result<()> {
    ensure!(
        TRACKS.contains(&request.track.as_str()),
        "Unknown VIrage track"
    );
    ensure!(
        matches!(request.repeats, 1 | 3 | 5) && request.variants.len() <= 3,
        "Invalid benchmark series"
    );
    config.validate()?;
    let variants: Vec<_> = std::iter::once(None)
        .chain(request.variants.iter().map(Some))
        .map(|variant| variant_config(config, variant, request.uncapped))
        .collect::<Result<_>>()?;
    // Ordinary Win32 paths: a verbatim prefix would reach the game's virtual drive.
    let core = std::path::absolute(&config.paths.larp_exe)?;
    let game = std::path::absolute(config.paths.game_dir.join(GAME_EXE))?;
    let data = config::data_dir(&config.paths.data_dir)?;
    let title_settings = settings::read_optional(&settings::path(&data))?;
    let (virage_version, package) = require_installed(base)?;
    let track = if matches!(
        request.track.as_str(),
        "virage-reference" | "atlantic" | "atlantic-day-night"
    ) {
        package.join("tracks")
    } else {
        package.join("tracks/zones")
    }
    .join(format!("{}.toml", request.track));
    ensure!(
        track.is_file(),
        "VIrage track is missing: {}",
        track.display()
    );
    let adapter = crate::hardware::detect().gpu;
    let history = base.join("benchmarks");
    fs::create_dir_all(&history)?;
    let scratch = tempfile::tempdir_in(base)?;
    let batch = scratch
        .path()
        .file_name()
        .context("Invalid benchmark series directory")?
        .to_string_lossy()
        .into_owned();
    for (variant, (config, overrides)) in variants.into_iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        // The run's own copy of the title settings: the player's file is never changed.
        let isolated = scratch.path().join(variant.to_string());
        let ini = settings::path(&isolated);
        settings::atomic_write(&ini, title_settings.as_bytes())?;
        let mut values = settings::load(&isolated)?;
        if config.launch.renderer == "native" {
            values.insert("live_vsync".into(), native_interval(&title_settings).into());
        }
        let play = crate::process::benchmark_command(config.clone())?;
        let native = config.launch.renderer == "native";
        // A fixed folder: LARP_MODS_DIR is part of the pipeline warm manifest's
        // identity, so a new path for every run would make the core rebuild
        // every pipeline at startup instead of reusing the previous run's list.
        let mods = base.join("benchmark-mods");
        let mut warmed = false;
        for repeat in u8::from(!request.warmup)..=request.repeats {
            if cancel.is_cancelled() {
                break;
            }
            if !native {
                fs::create_dir_all(&mods)?;
                clear_leftover_mod(&mods)?;
            }
            let dir = tempfile::Builder::new()
                .prefix("run-")
                .tempdir_in(&history)?
                .keep();
            let settings = ini.parent().context("Missing settings directory")?;
            let mut runner = benchmark_runner(&play, native, &package, &track, settings, &dir)?;
            let snapshot = settings_for_run(&mut runner, &play, &config, &values, &overrides);
            runner
                .current_dir(&package)
                .stdin(Stdio::null())
                .stdout(File::create(dir.join("runner.log"))?)
                .stderr(File::create(dir.join("runner-errors.log"))?)
                .env_remove("BENCHMARK_BOOT_FALLBACK")
                .env_remove("VIRAGE_SCOUT");
            if native {
                runner
                    .env_remove("LARP_MNK_BINDINGS")
                    .env_remove("VODKA_NATIVE_VISE")
                    .env_remove("LARP_MODS_DIR")
                    .env_remove("LARP_MODS_DIR_ONLY")
                    .env("LARP_DATA_DIR", &isolated);
            } else {
                isolate_mods(&mut runner, &mods);
                runner
                    .arg("--track")
                    .arg(&track)
                    .arg("--executable")
                    .arg(&core)
                    .arg("--game")
                    .arg(&game)
                    .arg("--title-settings")
                    .arg(settings)
                    .arg("--runs")
                    .arg(&dir)
                    .arg("--cache")
                    .arg(&config.paths.cache_dir)
                    .arg("--mods-dir")
                    .arg(&mods)
                    .args(["--env-prefix", "LARP_", "--startup-timeout", "900"])
                    .args(port_args(&play));
            }
            let mut meta = Metadata {
                batch: batch.clone(),
                variant,
                repeat,
                warmup: repeat == 0,
                warmed,
                started: now(),
                duration: None,
                track: request.track.clone(),
                status: "running".into(),
                message: None,
                settings: snapshot,
                vodka: crate::updater::CURRENT_VERSION.to_owned(),
                virage: virage_version.clone(),
                adapter: adapter.clone(),
                totals: None,
            };
            execute_run(runner, control, cancel, &dir, &mut meta)?;
            if meta.warmup {
                warmed = meta.status == "complete";
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn run(_: &Path, _: &Config, _: &Request, _: &Control, _: &CancellationToken) -> Result<()> {
    anyhow::bail!("VIrage requires Windows");
}

// Load VIrage's DLL without inheriting the player's executable-side mods.
fn isolate_mods(runner: &mut Command, mods: &Path) {
    runner
        .env("LARP_MODS_DIR", mods)
        .env("LARP_MODS_DIR_ONLY", "1")
        .env("VISE_XINPUT_NO_BOOTSTRAP", "1")
        .env_remove("LARP_NO_MODS");
}

/// VIrage refuses a mods folder that still holds its DLL or its copy of the track, and
/// takes a log folder there for another installation's. A stopped run leaves all three.
/// The core can keep them open for a moment after the previous run's game exits, so
/// wait for it.
fn clear_leftover_mod(mods: &Path) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    clear(&mods.join("virage.dll"), |path| fs::remove_file(path), deadline)?;
    for folder in ["virage-track", "VIrage"] {
        clear(&mods.join(folder), |path| fs::remove_dir_all(path), deadline)?;
    }
    Ok(())
}

fn clear(path: &Path, remove: impl Fn(&Path) -> std::io::Result<()>, deadline: std::time::Instant) -> Result<()> {
    loop {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if std::time::Instant::now() >= deadline => {
                anyhow::bail!("Cannot remove {}: {e}", path.display())
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_shows_the_video_memory_its_core_recorded() {
        let run = tempfile::tempdir().unwrap();
        assert!(vram(run.path()).is_none());
        let data = run.path().join("20261225T000000Z-1").join("data");
        let file = settings::path(&data).with_file_name("vram-observed.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut record = serde_json::to_value(crate::budget::vram::Settings::default()).unwrap();
        record.as_object_mut().unwrap().extend(
            serde_json::json!({
                "schema": 1, "windows": 7, "gpu": "RTX 3070", "driverVersion": "1.2.3.4",
                "peakUsedMb": 5930, "medianUsedMb": 5363, "medianBudgetMb": 7168,
                "maxPressureLevel": 0, "overTargetSamples": 0, "totalSamples": 6030
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();
        let seen = vram(run.path()).unwrap();
        assert_eq!((seen.peak_mb, seen.median_mb, seen.budget_mb), (5930, 5363, 7168));
        assert!(!settings::load_vram_observed(&data).unwrap().native);
        record["native"] = true.into();
        fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(settings::load_vram_observed(&data).unwrap().native);
        assert_eq!(vram(run.path()).unwrap().peak_mb, 5930);
        fs::write(&file, b"{}").unwrap();
        assert!(vram(run.path()).is_none());
    }

    #[test]
    fn a_run_of_virage_1_shows_its_slow_frames_over_all_passes() {
        let run = tempfile::tempdir().unwrap();
        let dir = run.path().join("20261228T000000Z-1");
        let mut passes = Vec::new();
        for (n, times) in [(1, 1..=600), (2, 601..=1000)] {
            let folder = dir.join(format!("virage/pass_{n:02}"));
            fs::create_dir_all(&folder).unwrap();
            let rows: String = times.map(|ms| format!("0,1.000,{ms}.0000,1.0,0,0,0,0,1\n")).collect();
            let head = "# virage_csv: 1\nframe_idx,elapsed_ms,dt_ms,inst_fps,pos_x,pos_y,pos_z,sys_pause,live\n";
            fs::write(folder.join("run_01.csv"), format!("{head}{rows}")).unwrap();
            passes.push(serde_json::json!({
                "name": "p", "document": format!("virage/pass_{n:02}/run_01.json"),
                "summary": {"frames": 9, "avg_fps": 50.0, "p95_ms": 21.0, "p99_ms": 25.5}
            }));
        }
        let mut report = serde_json::json!({"status": "complete", "track": {"sha256": "a"}, "summary": {"frames": 18, "fps_mean": 48.5}, "passes": passes});
        let save = |report: &serde_json::Value| fs::write(dir.join("run.json"), report.to_string()).unwrap();
        save(&report);
        // Nearest rank over 1..=1000 ms, as in VIrage's own test.
        let whole = Summary { fps_mean: 48.5, frametime_p95_ms: 950.0, frametime_p99_ms: 990.0 };
        assert_eq!(totals(run.path()), Some(whole));
        let read: Report = super::report(run.path()).unwrap();
        assert_eq!(read.passes[1].summary, Some(Summary { fps_mean: 50.0, frametime_p95_ms: 21.0, frametime_p99_ms: 25.5 }));
        // The page gets one form, whichever VIrage measured.
        assert_eq!(serde_json::to_value(&read.passes[0]).unwrap(), serde_json::json!({"name": "p", "summary": {"fps_mean": 50.0, "frametime_p95_ms": 21.0, "frametime_p99_ms": 25.5}}));
        report["passes"][0]["document"] = "../run_01.json".into();
        save(&report);
        assert_eq!(totals(run.path()), None);
        // Runs of 0.7 keep their own figures.
        report["summary"] = serde_json::json!({"fps_mean": 60.0, "frametime_p95_ms": 18.0, "frametime_p99_ms": 20.0});
        save(&report);
        assert_eq!(totals(run.path()).unwrap().fps_mean, 60.0);
    }

    #[test]
    fn what_a_stopped_run_left_in_the_benchmark_mods_goes() {
        let mods = tempfile::tempdir().unwrap();
        clear_leftover_mod(mods.path()).unwrap();
        fs::write(mods.path().join("virage.dll"), "x").unwrap();
        for folder in ["virage-track/zones", "VIrage"] {
            fs::create_dir_all(mods.path().join(folder)).unwrap();
        }
        fs::write(mods.path().join("virage-track/zones/a.toml"), "x").unwrap();
        clear_leftover_mod(mods.path()).unwrap();
        assert_eq!(fs::read_dir(mods.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_run_names_the_programs_that_kept_the_pc_busy() {
        let run = tempfile::tempdir().unwrap();
        assert!(busy(run.path(), 8).is_empty());
        let dir = run.path().join("20261225T000000Z-1");
        fs::create_dir_all(&dir).unwrap();
        let look = |overloaded: bool, chrome: f64| {
            serde_json::json!({
                "phase": "preflight", "overloaded": overloaded, "background_cpu_percent": 20.0,
                "top_cpu": [
                    {"PercentProcessorTime": chrome, "Name": "chrome#2", "IDProcess": 1},
                    {"PercentProcessorTime": 40.0, "Name": "chrome", "IDProcess": 2},
                    {"PercentProcessorTime": 80.0, "Name": "obs64", "IDProcess": 3},
                    {"PercentProcessorTime": 90.0, "Name": "WmiPrvSE#2", "IDProcess": 4},
                    {"PercentProcessorTime": 1.0, "Name": "dwm", "IDProcess": 5}
                ],
                "top_gpu": []
            })
            .to_string()
        };
        let text = [look(false, 800.0), look(true, 40.0), "{".into(), look(true, 200.0)];
        fs::write(dir.join("load.jsonl"), text.join("\n")).unwrap();
        let seen: Vec<_> = busy(run.path(), 8).into_iter().map(|b| (b.name, b.percent)).collect();
        assert_eq!(seen, [("chrome".to_owned(), 20), ("obs64".to_owned(), 10)]);
    }

    #[test]
    fn runner_loads_only_the_benchmark_mods() {
        let mut runner = Command::new("virage.exe");
        runner
            .env("LARP_NO_MODS", "1")
            .env("LARP_MODS_DIR", "player");
        isolate_mods(&mut runner, Path::new("benchmark-mods"));
        assert_eq!(env_value(&runner, "LARP_MODS_DIR"), Some("benchmark-mods"));
        assert_eq!(env_value(&runner, "LARP_MODS_DIR_ONLY"), Some("1"));
        assert_eq!(env_value(&runner, "VISE_XINPUT_NO_BOOTSTRAP"), Some("1"));
        assert!(
            runner
                .get_envs()
                .any(|(key, value)| key == "LARP_NO_MODS" && value.is_none())
        );
    }

    #[test]
    fn native_shaders_are_ready_only_after_the_game_compiled_them() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("native");
        let generation = root.join("000000000000000018f5d0236efdc7ec");
        let pipelines = root.join("cache/pipelines/pc");
        fs::create_dir_all(&generation).unwrap();
        fs::create_dir_all(&pipelines).unwrap();
        let write = |path: &Path, content: &[u8], seconds: u64| {
            fs::write(path, content).unwrap();
            let time = UNIX_EPOCH + Duration::from_secs(seconds);
            fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
        };
        write(&generation.join("larp.exe"), b"program", 100);
        write(&generation.join("render.pack"), b"shaders", 200);
        assert_eq!(native_ready(temp.path()), None, "no build is selected");
        fs::write(root.join("current"), "000000000000000018f5d0236efdc7ec\nkey\n").unwrap();
        assert_eq!(native_ready(temp.path()), None, "only Prepare Shaders ran");

        let record = pipelines.join("ready-5dd9eb5e3093c1ff.learned.bin");
        write(&record, b"HPCDONE4 and the rest", 150);
        assert_eq!(native_ready(temp.path()), None, "the shaders were made anew since");
        write(&record, b"something else", 300);
        assert_eq!(native_ready(temp.path()), None, "not Native's record");
        write(&record, b"HPCDONE4 and the rest", 300);
        assert_eq!(native_ready(temp.path()), Some(300_000));
        write(&pipelines.join("ready-0000000000000001.bin"), b"HPCDONE2 and the rest", 400);
        assert_eq!(native_ready(temp.path()), Some(400_000), "the newest record counts");

        fs::remove_file(generation.join("render.pack")).unwrap();
        assert_eq!(native_ready(temp.path()), None);
        assert_eq!(native_ready(Path::new("relative")), None);
    }

    #[test]
    fn cache_needs_nonempty_compiled_entries() {
        for (folder, len) in [("shaders", 62), ("pipelines/blobs", 30)] {
            let base = tempfile::tempdir().unwrap();
            let root = base.path().join("cache");
            assert!(!cache_ready(&root));
            let shard = root.join(folder).join("af");
            fs::create_dir_all(&shard).unwrap();
            assert!(!cache_ready(&root));
            fs::write(shard.join("pending.tmp"), "partial").unwrap();
            let entry = shard.join("b".repeat(len));
            fs::write(&entry, []).unwrap();
            assert!(!cache_ready(&root));
            fs::write(entry, "compiled").unwrap();
            assert!(cache_ready(&root));
        }
    }

    #[cfg(windows)]
    #[test]
    fn runner_exit_one_is_reported() {
        let control = Control::default();
        let mut command = Command::new("cmd.exe");
        command.args(["/C", "exit", "1"]);
        let error = supervise(command, &control.reset())
            .unwrap_err()
            .to_string();
        assert!(error.contains("1"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn failed_warmup_stops_series_and_records_exit_code() {
        let base = tempfile::tempdir().unwrap();
        let history = base.path().join("benchmarks");
        fs::create_dir(&history).unwrap();
        let control = Control::default();
        let result = (|| -> Result<()> {
            for repeat in 0..=1 {
                let dir = history.join(format!("run-{repeat}"));
                fs::create_dir(&dir)?;
                let mut meta = Metadata {
                    batch: "test".into(),
                    variant: 0,
                    repeat,
                    warmup: repeat == 0,
                    warmed: false,
                    started: now(),
                    duration: None,
                    track: "jason-house".into(),
                    status: "running".into(),
                    message: None,
                    settings: Values::new(),
                    vodka: "test".into(),
                    virage: "1.1.2".into(),
                    adapter: None,
                    totals: None,
                };
                let mut runner = Command::new("cmd.exe");
                runner.args(["/C", "exit", "1"]);
                execute_run(runner, &control, &control.reset(), &dir, &mut meta)?;
            }
            Ok(())
        })();
        assert!(result.unwrap_err().to_string().contains("1"));
        let history = overview(base.path(), &control, base.path());
        assert_eq!(history.runs.len(), 1);
        let warmup = &history.runs[0].meta;
        assert!(warmup.warmup);
        assert_eq!(warmup.status, "failed");
        assert!(warmup.message.as_deref().unwrap().contains("1"));
        assert!(
            warmup
                .message
                .as_deref()
                .unwrap()
                .contains("runner-errors.log")
        );
        assert!(report::<Outcome>(&base.path().join("benchmarks/run-0")).is_none());
    }

    #[test]
    fn results_of_a_running_benchmark_are_not_read_until_it_ends() {
        let base = tempfile::tempdir().unwrap();
        let control = Control::default();
        for (id, status) in [("run-0", "running"), ("run-1", "complete"), ("run-2", "running")] {
            let dir = base.path().join("benchmarks").join(id);
            fs::create_dir_all(dir.join("result")).unwrap();
            let meta = Metadata {
                batch: "test".into(),
                variant: 0,
                repeat: 1,
                warmup: false,
                warmed: false,
                started: 1,
                duration: None,
                track: "jason-house".into(),
                status: status.into(),
                message: None,
                settings: Values::new(),
                vodka: "test".into(),
                virage: "1.1.2".into(),
                adapter: None,
                totals: None,
            };
            write_metadata(&dir, &meta).unwrap();
            fs::write(
                dir.join("result/run.json"),
                r#"{"track":{"sha256":"a"},"passes":[{"name":"p","summary":null}]}"#,
            )
            .unwrap();
        }
        control.start_run(&base.path().join("benchmarks/run-2"));
        let passes = |active: bool| -> Vec<_> {
            control.active.store(active, Ordering::Release);
            overview(base.path(), &control, base.path())
                .runs
                .into_iter()
                .map(|run| (run.id, run.meta.status, run.passes.len()))
                .collect()
        };
        let run = |id: &str, status: &str, passes| (id.to_owned(), status.to_owned(), passes);
        // Finished runs, and one cut short in an earlier batch, keep their results on the page
        // while another one flies.
        assert_eq!(
            passes(true),
            [
                run("run-2", "running", 0),
                run("run-1", "complete", 1),
                run("run-0", "interrupted", 1)
            ]
        );
        assert_eq!(
            passes(false),
            [
                run("run-2", "interrupted", 1),
                run("run-1", "complete", 1),
                run("run-0", "interrupted", 1)
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn contaminated_exit_stops_the_series_and_keeps_the_reason() {
        let error = contaminated_exit(r#""Background CPU load too high""#, 19);
        assert!(error.contains("Background CPU load too high"), "{error}");
        assert!(error.contains("19"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn contaminated_report_stops_the_series_even_on_successful_exit() {
        assert_eq!(contaminated_exit(r#""Focus lost""#, 0), "Focus lost");
        assert_eq!(contaminated_exit("null", 0), DISTURBED);
    }

    #[cfg(windows)]
    #[test]
    fn contaminated_exit_three_explains_a_missing_reason() {
        assert_eq!(contaminated_exit("null", 3), DISTURBED);
        assert_eq!(contaminated_exit(r#""   ""#, 3), DISTURBED);
    }

    #[cfg(windows)]
    fn contaminated_exit(reason: &str, code: u8) -> String {
        let base = tempfile::tempdir().unwrap();
        let history = base.path().join("benchmarks");
        fs::create_dir(&history).unwrap();
        let control = Control::default();
        let result = (|| -> Result<()> {
            for repeat in 1..=3 {
                let dir = history.join(format!("run-{repeat}"));
                fs::create_dir(&dir)?;
                fs::write(
                    dir.join("runner.cmd"),
                    format!(
                        "@echo off\r\nmkdir result\r\necho {{\"status\":\"contaminated\",\"reason\":{reason}}} >result\\run.json\r\nexit /b {code}\r\n"
                    ),
                )?;
                let mut runner = Command::new("cmd.exe");
                runner.current_dir(&dir).args(["/D", "/C", r".\runner.cmd"]);
                let mut meta = Metadata {
                    batch: "test".into(),
                    variant: 0,
                    repeat,
                    warmup: false,
                    warmed: false,
                    started: now(),
                    duration: None,
                    track: "jason-house".into(),
                    status: "running".into(),
                    message: None,
                    settings: Values::new(),
                    vodka: "test".into(),
                    virage: "1.1.2".into(),
                    adapter: None,
                    totals: None,
                };
                execute_run(runner, &control, &control.reset(), &dir, &mut meta)?;
            }
            Ok(())
        })();
        let error = result.unwrap_err().to_string();
        let history = overview(base.path(), &control, base.path());
        assert_eq!(history.runs.len(), 1);
        assert_eq!(history.runs[0].meta.status, "contaminated");
        assert_eq!(
            history.runs[0].meta.message.as_deref(),
            Some(error.as_str())
        );
        error
    }

    #[test]
    fn only_existing_run_directories_can_be_managed() {
        let base = tempfile::tempdir().unwrap();
        let control = Control::default();
        let run = base.path().join("benchmarks/run-1");
        fs::create_dir_all(&run).unwrap();
        for other in [base.path().join("foo"), base.path().join("benchmarks/a/b")] {
            fs::create_dir_all(&other).unwrap();
            fs::write(other.join("vodka.json"), "{}").unwrap();
        }
        for drive in 'A'..='Z' {
            assert!(run_directory(base.path(), &format!(r"{drive}:\x")).is_err());
        }
        for id in ["../foo", "..", "a/b", "", "run-1"] {
            assert!(run_directory(base.path(), id).is_err());
            assert!(delete_run(base.path(), id, &control).is_err());
        }
        fs::write(run.join("vodka.json"), "{}").unwrap();
        for id in [
            "run-1/",
            "run-1/.",
            "run-1.",
            "run-1 ",
            r"run-1\",
            "run-1:stream",
        ] {
            assert!(run_directory(base.path(), id).is_err());
        }
        assert_eq!(run_directory(base.path(), "run-1").unwrap(), run);
        control.active.store(true, Ordering::Release);
        assert!(delete_run(base.path(), "run-1", &control).is_err());
        assert!(run.is_dir());
        control.active.store(false, Ordering::Release);
        delete_run(base.path(), "run-1", &control).unwrap();
        assert!(!run.exists());
    }

    #[test]
    fn version_and_release_parsers_validate_inputs() {
        assert_eq!(parse_version("v1.1.2"), Some((1, 1, 2)));
        assert_eq!(parse_version("1.0.0"), Some((1, 0, 0)));
        for bad in ["", "1.0", "1.0.0-beta.1", "v1.0.x", "../1.0.0", "1.0.0.1"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert_eq!(
            installed_version_from_dir(OsStr::new("virage-v1.1.2-win-x64")),
            Some(((1, 1, 2), "1.1.2".into()))
        );
        assert_eq!(installed_version_from_dir(OsStr::new("virage-v1.01.2-win-x64")), None);
        assert_eq!(installed_version_from_dir(OsStr::new("virage-v1.0.0-linux-x64")), None);
        let hash = "387703bc62c8e44c2cbf9a6fe3af3fd9f782b0f5963d8e18be1a2893b0bc84b7";
        let sums = format!("{hash}  virage-v1.1.2-win-x64.zip\n{hash}  other.zip\n");
        assert_eq!(parse_sha256_line(&sums, "virage-v1.1.2-win-x64.zip").as_deref(), Some(hash));
        assert_eq!(parse_sha256_line(&sums, "virage-v1.0.0-win-x64.zip"), None);
        assert_eq!(parse_sha256_line("notahash  virage-v1.1.2-win-x64.zip", "virage-v1.1.2-win-x64.zip"), None);
        let release = serde_json::json!({
            "tag_name": "v1.1.2",
            "draft": false,
            "prerelease": false,
            "assets": [
                { "name": "virage-v1.1.2-win-x64.zip", "size": 11643017 },
                { "name": "SHA256SUMS", "size": 392 }
            ]
        });
        assert_eq!(
            parse_latest_release(release.to_string().as_bytes()).unwrap(),
            ReleaseAssetInfo { version: "1.1.2".into(), parsed: (1, 1, 2), size_bytes: 11643017 }
        );
        let next = release.to_string().replace("1.1.2", "2.0.0");
        assert!(parse_latest_release(next.as_bytes()).unwrap_err().to_string().contains("newer launcher"));
        assert!(parse_latest_release(br#"{"tag_name":"v1.1.2","draft":true,"assets":[]}"#).is_err());
        assert!(parse_latest_release(br#"{"tag_name":"v1.1.2","assets":[{"name":"SHA256SUMS","size":1}]}"#).is_err());
        assert!(parse_latest_release(br#"{"tag_name":"v1.1.2","assets":[{"name":"virage-v1.1.2-win-x64.zip","size":1}]}"#).is_err());
    }

    /// A VIrage package for tests, as a ZIP file with the given entries.
    fn archive(package: &str, files: &[&str]) -> File {
        let mut zip = zip::ZipWriter::new(tempfile::tempfile().unwrap());
        for file in files {
            zip.start_file(format!("{package}/{file}"), zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(b"new").unwrap();
        }
        zip.finish().unwrap()
    }

    const FILES: [&str; 4] = ["virage.exe", "tools/virage.dll", "tools/VIrage-App.exe", "manifest.json"];

    #[test]
    fn install_update_and_removal_leave_no_other_files() {
        let base = tempfile::tempdir().unwrap();
        let tools = base.path().join("benchmark-tools");
        fs::create_dir_all(&tools).unwrap();
        let control = Control::default();
        let cancel = control.reset();
        for version in ["1.0.0", "1.1.2"] {
            let package = package_name(version);
            assert!(unpack(&tools, &package, archive(&package, &FILES), &cancel).unwrap());
            assert_eq!(installed_package(base.path()).unwrap().0, version);
            assert_eq!(fs::read_dir(&tools).unwrap().count(), 1);
        }
        remove(base.path(), &control).unwrap();
        assert_eq!(fs::read_dir(&tools).unwrap().count(), 0);
    }

    #[test]
    fn a_failed_or_cancelled_update_keeps_the_installed_version() {
        use std::{io::Read, net::TcpListener};
        let base = tempfile::tempdir().unwrap();
        let tools = base.path().join("benchmark-tools");
        fs::create_dir_all(&tools).unwrap();
        let control = Control::default();
        let cancel = control.reset();
        let old = package_name("1.0.0");
        assert!(unpack(&tools, &old, archive(&old, &FILES), &cancel).unwrap());
        let kept = || {
            assert_eq!(installed_package(base.path()).unwrap().0, "1.0.0");
            assert_eq!(fs::read_dir(&tools).unwrap().count(), 1);
        };

        let new = package_name("1.1.2");
        assert!(unpack(&tools, &new, archive(&new, &FILES[..2]), &cancel).is_err());
        kept();
        let mut broken = tempfile::tempfile().unwrap();
        broken.write_all(b"not a zip").unwrap();
        assert!(unpack(&tools, &new, broken, &cancel).is_err());
        kept();

        // A wrong checksum, a missing file and no connection.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (response, expected) in [
            (Some("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx"), "SHA-256 mismatch for virage-v1.1.2-win-x64."),
            (Some("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"), "Could not download VIrage. HTTP error 404."),
            (None, "Could not download VIrage. Connection failed."),
        ] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let request = client.get(format!("http://{}", server.local_addr().unwrap()));
            let error = thread::scope(|scope| {
                match response {
                    Some(response) => {
                        scope.spawn(move || {
                            let (mut socket, _) = server.accept().unwrap();
                            assert!(socket.read(&mut [0; 1024]).unwrap() > 0);
                            socket.write_all(response.as_bytes()).unwrap();
                        });
                    }
                    None => drop(server),
                }
                download(request, &cancel, &tools, &new, &"0".repeat(64)).unwrap_err()
            });
            assert!(format!("{error:#}").starts_with(expected), "{error:#}");
            kept();
        }

        control.stop();
        assert!(!unpack(&tools, &new, archive(&new, &FILES), &cancel).unwrap());
        kept();
    }

    #[cfg(windows)]
    #[test]
    fn a_version_in_use_is_not_half_removed() {
        use std::os::windows::fs::OpenOptionsExt;
        let base = tempfile::tempdir().unwrap();
        let tools = base.path().join("benchmark-tools");
        fs::create_dir_all(&tools).unwrap();
        let control = Control::default();
        let package = package_name("1.1.2");
        assert!(unpack(&tools, &package, archive(&package, &FILES), &control.reset()).unwrap());
        let open = fs::OpenOptions::new().read(true).share_mode(1)
            .open(tools.join(&package).join("virage.exe")).unwrap();
        assert_eq!(remove(base.path(), &control).unwrap_err().to_string(), "VIrage is in use. Close it and try again.");
        assert!(complete(&tools.join(&package)));
        drop(open);
        remove(base.path(), &control).unwrap();
    }

    #[test]
    fn installed_package_picks_highest_complete_version_and_is_optional() {
        let base = tempfile::tempdir().unwrap();
        let control = Control::default();
        assert!(installed_package(base.path()).is_none());
        assert!(require_installed(base.path()).is_err());
        let status = overview(base.path(), &control, base.path());
        assert!(!status.virage_installed && status.virage_version.is_none() && !status.downloading);
        let write_complete = |ver: &str| {
            let dir = base.path().join("benchmark-tools").join(package_name(ver));
            fs::create_dir_all(dir.join("tools")).unwrap();
            for file in ["virage.exe", "tools/virage.dll", "tools/VIrage-App.exe", "manifest.json"] {
                fs::write(dir.join(file), []).unwrap();
            }
            dir
        };
        let old = write_complete("1.0.0");
        let latest = write_complete("1.1.2");
        let incomplete = base.path().join("benchmark-tools").join(package_name("2.0.0"));
        fs::create_dir_all(&incomplete).unwrap();
        assert_eq!(installed_package(base.path()), Some(("1.1.2".into(), latest.clone())));
        let status = overview(base.path(), &control, base.path());
        assert!(status.virage_installed && status.virage_version.as_deref() == Some("1.1.2"));
        remove_other_versions(&base.path().join("benchmark-tools"), &package_name("1.1.2"));
        assert!(!old.exists() && latest.exists() && !incomplete.exists());
        control.active.store(true, Ordering::Release);
        assert!(remove(base.path(), &control).is_err());
        assert!(latest.exists());
        control.active.store(false, Ordering::Release);
        remove(base.path(), &control).unwrap();
        assert!(!latest.exists());
    }

    #[test]
    fn stop_interrupts_stalled_headers_and_partial_downloads() {
        use std::{io::Read, net::TcpListener, sync::mpsc};
        for partial in [false, true] {
            let base = tempfile::tempdir().unwrap();
            let control = Control::default();
            let cancel = control.reset();
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let request = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap()
                .get(format!("http://{}", server.local_addr().unwrap()));
            let (tx, rx) = mpsc::channel();
            thread::scope(|scope| {
                scope.spawn(|| {
                    tx.send(download(request, &cancel, base.path(), "virage-v1.1.2-win-x64", &"0".repeat(64))).unwrap();
                });
                let (mut socket, _) = server.accept().unwrap();
                let mut buf = [0; 1024];
                assert!(socket.read(&mut buf).unwrap() > 0);
                if partial {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\nx")
                        .unwrap();
                }
                control.stop();
                assert!(
                    rx.recv_timeout(Duration::from_secs(2))
                        .unwrap()
                        .unwrap()
                        .is_none()
                );
            });
            assert_eq!(fs::read_dir(base.path()).unwrap().count(), 0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn explicit_cancellation_is_recorded_separately() {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::default();
        let cancel = control.reset();
        control.stop();
        let mut meta = Metadata {
            batch: "test".into(),
            variant: 0,
            repeat: 0,
            warmup: true,
            warmed: false,
            started: now(),
            duration: None,
            track: "jason-house".into(),
            status: "running".into(),
            message: None,
            settings: Values::new(),
            vodka: "test".into(),
            virage: "1.1.2".into(),
            adapter: None,
            totals: None,
        };
        let mut runner = Command::new("cmd.exe");
        runner.args(["/C", "exit", "1"]);
        execute_run(runner, &Control::default(), &cancel, dir.path(), &mut meta).unwrap();
        let saved: Metadata = read_json(&dir.path().join("vodka.json")).unwrap();
        assert_eq!(saved.status, "cancelled");
        assert!(saved.message.is_none());
    }

    #[cfg(windows)]
    #[test]
    fn native_benchmark_delegates_the_track_and_records_the_selected_renderer() {
        let paths = ["package", "track", "settings", "series"].map(Path::new);
        let build = |play: &Command, native| {
            benchmark_runner(play, native, paths[0], paths[1], paths[2], paths[3])
        };
        let mut play = Command::new("vodka-native.exe");
        play.args(["play", "game", "--hosted", "--card-budget", "2048"])
            .env("LARP_CONSOLE", "series-s")
            .env("LARP_XESS_FG", "3");
        let mut runner = build(&play, true).unwrap();
        assert_eq!(runner.get_program(), play.get_program());
        assert_eq!(runner.get_args().collect::<Vec<_>>(), [
            "play", "game", "--hosted", "--card-budget", "2048", "--virage",
            "package", "track", "settings", "series",
        ].map(OsStr::new));
        let mut config = Config::default();
        config.launch.renderer = "native".into();
        let (config, changes) = variant_config(&config, None, false).unwrap();
        let snapshot = settings_for_run(&mut runner, &play, &config, &Values::new(), &changes);
        assert_eq!(snapshot["renderer"], "native");
        assert_eq!(env_value(&runner, "LARP_CONSOLE"), Some("series-s"));
        assert_eq!(env_value(&runner, "LARP_FRAME_GENERATION"), Some("off"));
        assert_eq!(env_value(&runner, "LARP_XESS_FG"), Some("0"));
        play.env("LARP_NO_MODS", "1");
        assert!(build(&play, true).is_err());
        let normal = build(&Command::new("vodka-continued.exe"), false).unwrap();
        assert_eq!(Path::new(normal.get_program()), paths[0].join("virage.exe"));
    }

    #[test]
    fn native_benchmark_uncapped_beats_the_saved_refresh_interval() {
        let ini = "live_vsync=3\nlive_vsync=half\nlive_vsync=unknown";
        assert_eq!(native_interval(ini), "half");
        assert_eq!(native_interval("live_vsync=4"), "quarter");
        assert_eq!(native_interval("live_vsync=2\nlive_vsync=default"), "off");
        let mut base = Config::default();
        base.launch.renderer = "native".into();
        let values = Values::from([("live_vsync".into(), native_interval(ini).into())]);
        for (uncapped, launch, expected, env) in [
            (true, false, "off", Some("0")),
            (true, true, "off", Some("0")),
            (false, false, "half", None),
            (false, true, "on", Some("1")),
        ] {
            base.launch.vsync = launch;
            let (config, changes) = variant_config(&base, None, uncapped).unwrap();
            let mut play = Command::new("vodka-native.exe");
            if config.launch.vsync {
                play.env("LARP_VSYNC", "1");
            }
            let mut runner = Command::new(play.get_program());
            let snapshot = settings_for_run(&mut runner, &play, &config, &values, &changes);
            assert_eq!(snapshot["vsync"], expected);
            assert_eq!(env_value(&runner, "LARP_VSYNC"), env);
        }
    }

    #[test]
    fn uncapped_runs_use_the_numeric_cap_and_never_generate_frames() {
        let mut base = Config::default();
        base.launch.vsync = true;
        let values = Values::from([("frame_pacing".into(), "on".into())]);
        let (config, overrides) = variant_config(&base, None, true).unwrap();
        assert!(!config.launch.vsync);
        let mut runner = Command::new("virage.exe");
        let snapshot = settings_for_run(
            &mut runner,
            Command::new("vodka-continued.exe").env("LARP_XESS_FG", "3"),
            &config,
            &values,
            &overrides,
        );
        assert_eq!(env_value(&runner, "LARP_XESS_FG"), Some("0"));
        assert_eq!(snapshot["vsync"], "off");
        assert_eq!(snapshot["renderer"], "normal");
        assert_eq!(snapshot["frame_pacing"], "off");
        assert_eq!(env_value(&runner, "LARP_FRAME_PACING"), Some("off"));
        assert_eq!(snapshot["frame_rate"], "unlimited");
        assert_eq!(snapshot["frame_generation"], "off");
        assert_eq!(env_value(&runner, "LARP_FRAME_RATE"), Some("1000"));
        assert_eq!(env_value(&runner, "LARP_FRAME_GENERATION"), Some("off"));

        let (config, overrides) = variant_config(&base, None, false).unwrap();
        assert!(config.launch.vsync);
        let mut runner = Command::new("virage.exe");
        let snapshot = settings_for_run(
            &mut runner,
            &Command::new("vodka-continued.exe"),
            &config,
            &values,
            &overrides,
        );
        assert_eq!(snapshot["vsync"], "on");
        assert_eq!(snapshot["frame_pacing"], "on");
        assert_eq!(env_value(&runner, "LARP_FRAME_PACING"), None);
        assert_eq!(env_value(&runner, "LARP_FRAME_RATE"), None);
    }

    #[test]
    fn the_core_arguments_reach_virage_without_the_title_arguments() {
        let mut play = Command::new("vodka-continued.exe");
        play.args([
            "run",
            "game.exe",
            "--execute",
            "--console",
            "series-x",
            "--",
            "-skipToIIS",
        ]);
        assert_eq!(port_args(&play), ["--arg=--console", "--arg=series-x"]);
    }

    #[test]
    fn the_upscaler_mode_reaches_the_core_as_its_render_scale() {
        assert_eq!(launch_value("upscaler_mode", "performance"), "0.5");
        assert_eq!(launch_value("upscaler", "dlss"), "dlss");
    }

    #[test]
    fn a_variant_changes_only_what_it_names() {
        let variant = Variant {
            resolution: "current".into(),
            profile: "series-x".into(),
            upscaler: "dlss".into(),
            upscaler_mode: "current".into(),
            texture_detail: "current".into(),
        };
        let (config, overrides) =
            variant_config(&Config::default(), Some(&variant), false).unwrap();
        assert_eq!(config.launch.console, "series-x");
        assert_eq!(overrides.get("upscaler").map(String::as_str), Some("dlss"));
        assert!(!overrides.contains_key("upscaler_mode"));
        assert!(!overrides.contains_key("frame_rate"));
    }

    #[test]
    #[ignore = "Downloads VIrage from GitHub"]
    fn the_published_package_installs() {
        let base = tempfile::tempdir().unwrap();
        // An older version in place, so this is an update.
        let old = base.path().join("benchmark-tools").join(package_name("1.0.0"));
        fs::create_dir_all(old.join("tools")).unwrap();
        for file in FILES {
            fs::write(old.join(file), []).unwrap();
        }
        let found = check_update(base.path()).unwrap();
        assert!(found.update_available && found.installed_version.as_deref() == Some("1.0.0"));
        let version = install_latest(base.path(), Some(&found.latest_version), &CancellationToken::new()).unwrap().unwrap();
        assert_eq!(version, found.latest_version);
        let (_, installed) = installed_package(base.path()).unwrap();
        assert!(complete(&installed) && !old.exists());
        assert!(!check_update(base.path()).unwrap().update_available);
        for track in TRACKS {
            assert!(["tracks", "tracks/zones"].iter().any(|dir| installed.join(dir).join(format!("{track}.toml")).is_file()), "{track}");
        }
    }
}
