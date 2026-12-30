// SPDX-License-Identifier: GPL-3.0-or-later
//! Carry only verified shader inputs across an otherwise fresh Native preparation.
//! The normal Play key and the atomic current record stay compatible with older launchers.
use super::*;

#[cfg(test)]
mod tests;

const NOTE: &str = "render.pack.txt";
const PACK: &str = "render.pack";
const RECORD: &str = "render.pack.reuse";

pub(super) struct Source(String);

impl Source {
    pub(super) fn new(session: &Session) -> Result<Self> {
        // The other tools build or validate the new generation. The maker
        // itself checks adapter settings, wanted programs and both pipeline
        // histories on every make, including when a previous pack is present.
        let mut paths = vec![
            session.game.join(PROGRAM),
            session.game.join("shaders.rpf"),
            session.bin.join("shadermaker.exe"),
        ];
        if session.windows_10 {
            paths.push(session.sdk().join("D3D12/D3D12Core.dll"));
        }
        Ok(Self(digest(&paths, b"vodka-native-pack-inputs-v1")?))
    }

    fn proof(&self, dir: &Path, key: &str, output: &str) -> Result<String> {
        // current covers the executable, runtime and pack, but not the note.
        // Bind that note to both the published record and the maker inputs.
        digest(
            &[dir.join(NOTE)],
            format!("{}:{key}:{output}", self.0).as_bytes(),
        )
    }

    pub(super) fn record(&self, dir: &Path, key: &str, output: &str) -> Result<()> {
        let proof = self.proof(dir, key, output)?;
        fs::write(dir.join(RECORD), proof)?;
        Ok(())
    }

    fn seed(&self, root: &Path, dir: &Path) -> Result<bool> {
        let Some(old) = Generation::read(root)? else {
            return Ok(false);
        };
        if !ordinary(&old.dir, true)
            || ![RECORD, NOTE, PACK, "larp.exe", "hustler_game.dll"]
                .iter()
                .all(|file| ordinary(&old.dir.join(file), false))
        {
            return Ok(false);
        }
        let record = old.dir.join(RECORD);
        if record.metadata()?.len() != 64 {
            return Ok(false);
        }
        // Check the bytes in the destination. Never hard-link either file:
        // make can rewrite the note and replace the pack when it relinks.
        copy(&old.dir.join(NOTE), &dir.join(NOTE))?;
        if fs::read_to_string(record)? != self.proof(dir, &old.key, &old.output)? {
            return Ok(false);
        }
        let pack = dir.join(PACK);
        copy(&old.dir.join(PACK), &pack)?;
        Ok(output_with_pack(&old.dir, &pack)? == old.output)
    }

    pub(super) fn prepare(&self, session: &Session, dir: &Path, adapter: &str) -> Result<()> {
        let pack = dir.join(PACK);
        let mut maker = session.tool("shadermaker.exe");
        maker
            .env("VODKA_NATIVE_ADAPTER", adapter)
            .arg("make")
            .arg(&session.game)
            .arg(&pack)
            .arg("--cache")
            .arg(session.root.join("cache"));
        let mut check = session.tool("packtool.exe");
        check.arg("check").arg(&pack);
        self.prepare_with(&session.root, dir, |retry| {
            run(&mut maker)?;
            run_step(&mut check, retry)
        })
    }

    fn prepare_with(
        &self,
        root: &Path,
        dir: &Path,
        mut build: impl FnMut(bool) -> Result<bool>,
    ) -> Result<()> {
        // An old or interrupted generation must never prevent a clean prepare.
        if self.seed(root, dir).unwrap_or(false) {
            println!("Native: checking the previous shader pack against current inputs.");
            if build(true)? {
                return Ok(());
            }
            eprintln!("Native: previous shader pack rejected. Retrying without it.");
        }
        // Only this newly created directory is disposable. Do not touch
        // current, the previous generation or any shared pipeline history.
        for name in [NOTE, PACK] {
            if let Err(e) = fs::remove_file(dir.join(name))
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
        if !build(false)? {
            return Err("Native shader preparation failed.".into());
        }
        Ok(())
    }
}

fn ordinary(path: &Path, directory: bool) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            // FILE_ATTRIBUTE_REPARSE_POINT
            return false;
        }
    }
    if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    }
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut src = File::open(from)?;
    let mut dst = File::create_new(to)?;
    io::copy(&mut src, &mut dst)?;
    Ok(())
}
