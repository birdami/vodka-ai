// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

const ID: &str = "0123456789abcdef0123456789abcdef";
const CORE: &str = "sdk/D3D12/D3D12Core.dll";

struct Fixture {
    session: Session,
    old: PathBuf,
    next: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.session.root);
    }
}

impl Fixture {
    fn new() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let stamp = now.as_nanos();
        let root = env::temp_dir().join(format!("native-reuse-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let args = ["prepare".into(), root.display().to_string()];
        let mut session = Session::parse(&args, root.clone(), root.clone()).unwrap();
        session.windows_10 = true;
        let old = root.join(ID);
        let next = root.join("next");
        for dir in [&old, &next, &root.join("sdk/D3D12")] {
            fs::create_dir_all(dir).unwrap();
        }
        for name in [PROGRAM, "shaders.rpf", CORE].into_iter().chain(TOOLS) {
            fs::write(root.join(name), b"data").unwrap();
        }
        for name in [PACK, NOTE, "larp.exe", "hustler_game.dll"] {
            fs::write(old.join(name), name).unwrap();
        }
        let output = output_hash(&old).unwrap();
        let source = Source::new(&session).unwrap();
        source.record(&old, "key", &output).unwrap();
        publish(&root, ID, "key", &output, false).unwrap();
        Self { session, old, next }
    }

    fn prepare(&self, build: impl FnMut(bool) -> Result<bool>) -> Result<()> {
        Source::new(&self.session)?.prepare_with(&self.session.root, &self.next, build)
    }

    fn clean_only(&self) {
        let mut attempts = vec![];
        self.prepare(|seeded| {
            attempts.push(seeded);
            assert!(!self.next.join(PACK).exists() && !self.next.join(NOTE).exists());
            Ok(true)
        })
        .unwrap();
        assert_eq!(attempts, [false]);
    }
}

#[test]
fn runtime_changes_seed_independent_copies() {
    let f = Fixture::new();
    for name in ["hustler.exe", "hustler_game.dll", "packtool.exe"] {
        fs::write(f.session.bin.join(name), b"next").unwrap();
    }
    f.prepare(|seeded| {
        assert!(seeded);
        for name in [PACK, NOTE] {
            let copy = f.next.join(name);
            assert_eq!(fs::read_to_string(&copy)?, name);
            fs::write(copy, b"changed")?;
            assert_eq!(fs::read_to_string(f.old.join(name))?, name);
        }
        Ok(true)
    })
    .unwrap();
}

#[test]
fn changed_translation_inputs_or_damaged_generation_start_clean() {
    for name in [PROGRAM, "shaders.rpf", "shadermaker.exe", CORE, "current"] {
        let f = Fixture::new();
        fs::write(f.session.root.join(name), b"diff").unwrap();
        f.clean_only();
    }
    for name in [RECORD, NOTE, PACK, "hustler_game.dll", "larp.exe"] {
        let f = Fixture::new();
        let file = f.old.join(name);
        fs::write(&file, vec![b'a'; file.metadata().unwrap().len() as usize]).unwrap();
        f.clean_only();
        fs::remove_file(file).unwrap();
        f.clean_only();
    }
}

#[test]
fn rejection_retries_once_but_interruption_stops_and_current_survives() {
    for (stop, recover) in [(false, true), (false, false), (true, false)] {
        let f = Fixture::new();
        let mut attempts = vec![];
        let result = f.prepare(|seeded| {
            attempts.push(seeded);
            if stop {
                return Err("interrupted".into());
            }
            assert_eq!(f.next.join(PACK).exists(), seeded);
            assert_eq!(f.next.join(NOTE).exists(), seeded);
            Ok(!seeded && recover)
        });
        assert_eq!(result.is_ok(), recover);
        assert_eq!(attempts, if stop { vec![true] } else { vec![true, false] });
        let current = Generation::read(&f.session.root).unwrap().unwrap();
        assert_eq!(current.selected("key").unwrap(), f.old);
    }
}
