//! Reads Windows' file of finished shader code into spare memory once the title is ready to play.
//!
//! The driver keeps the card's own code of every pipeline in a database of Windows', one a program
//! (`%LOCALAPPDATA%\D3DSCache\<number>\*_VEN_*.dxcache`), and looks a program up there in many small
//! reads. A pipeline the title wants for the first time while it plays waits for those. Read from one
//! end to the other, the file stays in memory nobody else needs: Windows takes that back at any time,
//! and nothing of it counts as this process's.
//!
//! The idea is CoinTosser's (Hustler V1, `crates/hustler-pc/src/render/driver.rs`, `9defafee`,
//! GPL-3.0-or-later). `LARP_SHADER_CACHE_READ_AHEAD=1`, off unless asked for.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// What stays free beside the file: a PC with less has better uses for its memory.
const SPARE: u64 = 4 << 30;
const PIECE: usize = 4 << 20;

/// The driver's file of the program that began at `since`: the largest one whose companions were
/// written after that. (The database itself is only written now and then, and other programs have
/// theirs open too, but small ones.)
fn of_this_run(cache: &Path, since: SystemTime) -> Option<(PathBuf, u64)> {
    let written = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|at| at >= since);
    std::fs::read_dir(cache)
        .ok()?
        .flatten()
        .filter_map(|folder| std::fs::read_dir(folder.path()).ok())
        .flat_map(|files| files.flatten().map(|file| file.path()))
        .filter(|path| path.extension().is_some_and(|e| e == "dxcache") && path.to_string_lossy().contains("_VEN_"))
        .filter(|path| ["-wal", "-shm"].iter().any(|end| written(Path::new(&format!("{}{end}", path.display())))))
        .filter_map(|path| std::fs::metadata(&path).ok().map(|m| (path, m.len())))
        .max_by_key(|&(_, bytes)| bytes)
}

/// Reads a file from one end to the other, if so much memory is `free`. `None`: it is not.
fn read_through(path: &Path, free: u64) -> std::io::Result<Option<u64>> {
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() > free {
        return Ok(None);
    }
    let mut piece = vec![0u8; PIECE];
    let mut bytes = 0;
    loop {
        match file.read(&mut piece)? {
            0 => return Ok(Some(bytes)),
            n => bytes += n as u64,
        }
    }
}

/// Starts it once, on a thread of its own.
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if !std::env::var("LARP_SHADER_CACHE_READ_AHEAD").is_ok_and(|v| matches!(v.trim(), "1" | "on" | "true")) {
            return;
        }
        let Some(cache) = std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("D3DSCache")) else { return };
        let _ = std::thread::Builder::new().name("larp-cache-ahead".into()).spawn(move || {
            let begun = Instant::now();
            let Some((path, size)) = of_this_run(&cache, process_start()) else {
                tracing::info!("shader cache read ahead: no file of this run in Windows' shader cache");
                return;
            };
            let free = crate::host::available_physical_ram().unwrap_or(0).saturating_sub(SPARE);
            match read_through(&path, free) {
                Ok(Some(bytes)) => tracing::info!(mb = bytes >> 20, ms = begun.elapsed().as_millis() as u64, "shader cache read ahead: Windows' file is in spare memory"),
                Ok(None) => tracing::info!(size_mb = size >> 20, spare_mb = free >> 20, "shader cache read ahead: left out, too little spare memory"),
                Err(error) => tracing::info!(%error, "shader cache read ahead: the file could not be read"),
            }
        });
    });
}

/// When this process began, a little early: times of files are not exact.
fn process_start() -> SystemTime {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let [mut made, mut gone, mut kernel, mut user] = [zero; 4];
    // SAFETY: this process, and four places for the answer.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut made, &mut gone, &mut kernel, &mut user) } == 0 {
        return SystemTime::now();
    }
    let hundreds = u64::from(made.dwHighDateTime) << 32 | u64::from(made.dwLowDateTime);
    // Hundreds of nanoseconds since 1601; 11,644,473,600 seconds of them lie before 1970.
    let since_1970 = Duration::from_nanos(hundreds.saturating_sub(116_444_736_000_000_000).saturating_mul(100));
    SystemTime::UNIX_EPOCH + since_1970.saturating_sub(Duration::from_secs(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let at = std::env::temp_dir().join(format!("larp-cacheahead-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&at).unwrap();
        at
    }

    #[test]
    fn the_file_of_this_run_is_the_large_one_that_is_in_use() {
        let cache = folder("which");
        let made = |folder: &str, file: &str, bytes: usize, old: bool| {
            let at = cache.join(folder);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join(file), vec![1u8; bytes]).unwrap();
            if old {
                let long_ago = SystemTime::now() - Duration::from_secs(86_400);
                std::fs::File::options().write(true).open(at.join(file)).unwrap().set_modified(long_ago).unwrap();
            }
        };
        // The largest belongs to a program that does not run; Direct3D's own has no card in its name.
        made("old", "a_VEN_10DE.dxcache", 9000, true);
        made("old", "a_VEN_10DE.dxcache-wal", 10, true);
        made("ours", "a_VEN_10DE.dxcache", 5000, true);
        made("ours", "a_VEN_10DE.dxcache-shm", 10, false);
        made("ours", "b.dxcache", 8000, false);
        made("ours", "b.dxcache-wal", 10, false);
        made("browser", "a_VEN_10DE.dxcache", 50, true);
        made("browser", "a_VEN_10DE.dxcache-wal", 10, false);
        let since = SystemTime::now() - Duration::from_secs(60);
        let found = of_this_run(&cache, since);
        assert_eq!(found, Some((cache.join("ours").join("a_VEN_10DE.dxcache"), 5000)));
        assert_eq!(of_this_run(&cache, SystemTime::now() + Duration::from_secs(60)), None);
        assert_eq!(of_this_run(&cache.join("none"), since), None);
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn it_is_read_whole_or_left_out() {
        let at = folder("read");
        let file = at.join("f");
        std::fs::write(&file, vec![7u8; PIECE + 11]).unwrap();
        assert_eq!(read_through(&file, u64::MAX).unwrap(), Some(PIECE as u64 + 11));
        assert_eq!(read_through(&file, PIECE as u64).unwrap(), None);
        assert!(read_through(&at.join("none"), u64::MAX).is_err());
        std::fs::remove_dir_all(&at).unwrap();
    }

    #[test]
    fn this_process_began_before_now() {
        let ago = SystemTime::now().duration_since(process_start()).unwrap();
        assert!(ago >= Duration::from_secs(2) && ago < Duration::from_secs(86_400), "{ago:?}");
    }
}
