//! Compiles the passes of path tracing (`src/full_pt/passes.txt`) and the softer filter of lamp shadows
//! (`shaders/smooth`) into `OUT_DIR`, so that no compiled shader has to be kept beside its source.

use std::path::{Path, PathBuf};
use std::process::Command;

const PASSES: &str = "src/full_pt";
const SMOOTH: &str = "../../shaders/smooth/b1eb5db361c10621.compute.hlsl";

struct Job {
    source: PathBuf,
    to: PathBuf,
    options: Vec<String>,
}

fn jobs(out: &Path) -> Vec<Job> {
    let list = Path::new(PASSES).join("passes.txt");
    let text = std::fs::read_to_string(&list).unwrap_or_else(|e| panic!("{}: {e}", list.display()));
    let big = std::env::var("VODKA_PT_BIG").as_deref() == Ok("1");
    let mut jobs: Vec<Job> = text
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut words = line.split_ascii_whitespace();
            let mut word = || words.next().unwrap_or_else(|| panic!("{}: {line}", list.display()));
            let (file, entry, name) = (word(), word(), word());
            let options = ["-E", entry, "-O3", "-Ges", "-WX", "-HV", "2021"]
                .into_iter()
                .chain(words)
                .chain(big.then_some("-DBIG"))
                .map(str::to_owned)
                .collect();
            Job { source: Path::new(PASSES).join(file).with_extension("hlsl"), to: out.join("full_pt").join(name).with_extension("dxil"), options }
        })
        .collect();
    jobs.push(Job {
        source: SMOOTH.into(),
        to: out.join("b1eb5db361c10621.smooth.dxil"),
        options: ["-E", "main", "-HV", "2021", "-O3", "-Qstrip_reflect"].map(str::to_owned).into(),
    });
    jobs
}

pub fn build(dxc: &Path, out: &Path) {
    for input in [PASSES, SMOOTH] {
        println!("cargo:rerun-if-changed={input}");
    }
    for name in ["DXC", "VODKA_PT_BIG"] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    std::fs::create_dir_all(out.join("full_pt")).expect("a folder for the passes");
    let jobs = jobs(out);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    // A few at a time: each is a process of its own.
    let failed: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.min(jobs.len()))
            .map(|first| {
                let jobs = &jobs;
                scope.spawn(move || jobs.iter().skip(first).step_by(threads).filter_map(|job| compile(dxc, job).err()).collect::<Vec<_>>())
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap()).collect()
    });
    assert!(failed.is_empty(), "shaders of our own:\n{}", failed.join("\n"));
}

fn compile(dxc: &Path, job: &Job) -> Result<(), String> {
    let run = Command::new(dxc)
        .args(["-nologo", "-T", "cs_6_6"])
        .args(&job.options)
        .arg("-Fo")
        .arg(&job.to)
        .arg(&job.source)
        .output()
        .map_err(|e| format!("dxc ({}) did not start: {e}; name the compiler in DXC", dxc.display()))?;
    if run.status.success() {
        return Ok(());
    }
    Err(format!("{}: {}", job.to.display(), String::from_utf8_lossy(&run.stderr).trim()))
}
