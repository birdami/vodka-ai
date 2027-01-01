//! The registry is separate from the title's save tree so an import or a
//! restore cannot change the selected user. Only XUIDs become path components.

use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

const DEFAULT: &str = "0009000000000001";
const VERSION: u32 = 1;
// Keep in sync with the launcher binary's save_import::TITLE.
const TITLE: &str = "7952987A";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub xuid: String,
    pub name: String,
}

impl Profile {
    pub fn gamertag(&self) -> &str {
        if self.xuid == DEFAULT {
            "Player"
        } else {
            &self.name
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u32,
    active_xuid: String,
    profiles: Vec<Profile>,
}

impl Registry {
    fn get(&self, xuid: &str) -> Result<&Profile> {
        self.profiles
            .iter()
            .find(|p| p.xuid == xuid)
            .context("Unknown save profile")
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.version == VERSION, "Unsupported save profile version");
        ensure!(
            self.get(DEFAULT)?.name == "Default",
            "Invalid default profile"
        );
        self.get(&self.active_xuid)?;
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for p in &self.profiles {
            ensure!(
                p.xuid.len() == 16
                    && p.xuid
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
                    && p.xuid.as_str() >= DEFAULT
                    && ids.insert(&p.xuid),
                "Invalid or duplicate profile ID"
            );
            validate_name(&p.name)?;
            ensure!(
                names.insert(p.name.to_lowercase()),
                "Duplicate profile name"
            );
        }
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<()> {
    // Use the same UTF-8 byte limit as the runtime's classic gamertag.
    ensure!(
        (1..=15).contains(&name.len())
            && name == name.trim()
            && !name.chars().any(char::is_control)
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.contains("..")
            && !name.ends_with('.'),
        "Invalid save profile name"
    );
    Ok(())
}

/// Check the entry itself, including dangling links and Windows junctions.
fn plain_entry(path: &Path) -> Result<Option<fs::Metadata>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Reparse point in save path"
        );
    }
    ensure!(
        !meta.is_symlink() && (meta.is_dir() || meta.is_file()),
        "Unexpected save entry"
    );
    Ok(Some(meta))
}

fn check_dirs(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && !path.components().any(|c| c == Component::ParentDir),
        "Expected an absolute data directory without traversal"
    );
    for dir in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if let Some(meta) = plain_entry(dir)? {
            ensure!(meta.is_dir(), "File in save directory path");
        }
    }
    Ok(())
}

struct Store {
    _lock: File,
    registry: Registry,
    path: PathBuf,
    roots: [PathBuf; 2],
}

impl Store {
    fn open(data_dir: &Path) -> Result<Self> {
        let roots = save_roots(data_dir)?;
        let dir = &roots[0];
        fs::create_dir_all(dir)?;
        let lock = dir.join("profiles.lock");
        ensure!(
            plain_entry(&lock)?.is_none_or(|m| m.is_file()),
            "Invalid profile lock"
        );
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)?;
        lock.lock()?;
        let path = dir.join("profiles.json");
        let (registry, exists) = read_registry(&path)?;
        let store = Self {
            _lock: lock,
            registry,
            path,
            roots,
        };
        if !exists {
            store.save()?;
        }
        Ok(store)
    }

    fn save(&self) -> Result<()> {
        self.registry.validate()?;
        let mut temp = NamedTempFile::new_in(self.path.parent().unwrap())?;
        serde_json::to_writer_pretty(&mut temp, &self.registry)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        Ok(())
    }

    fn create(&mut self, name: &str, source: Option<&str>) -> Result<Profile> {
        validate_name(name)?;
        if let Some(id) = source {
            self.registry.get(id)?;
            check_profile(&self.roots, id)?;
        }
        let mut id = u64::from_str_radix(DEFAULT, 16)? + 1;
        let xuid = loop {
            let candidate = format!("{id:016X}");
            if !self.registry.profiles.iter().any(|p| p.xuid == candidate)
                && plain_entry(&self.roots[0].join(&candidate))?.is_none()
                && plain_entry(&self.roots[1].join(&candidate))?.is_none()
            {
                break candidate;
            }
            id = id.checked_add(1).context("No free profile ID")?;
        };
        let profile = Profile {
            xuid,
            name: name.into(),
        };
        self.registry.profiles.push(profile.clone());
        self.registry.validate()?;
        let mut created = Vec::new();
        let result = (|| {
            for root in &self.roots {
                fs::create_dir_all(root)?;
                let target = root.join(&profile.xuid);
                fs::create_dir(&target)?;
                created.push(target.clone());
                if let Some(source) = source
                    && plain_entry(&root.join(source))?.is_some()
                {
                    walk(&root.join(source), Some(&target))?;
                }
            }
            self.save()
        })();
        if let Err(error) = result {
            for target in created {
                fs::remove_dir_all(target).context("Cleaning up an incomplete profile")?;
            }
            return Err(error);
        }
        Ok(profile)
    }

    fn delete(&mut self, xuid: &str, confirm_name: &str) -> Result<()> {
        ensure!(
            xuid != DEFAULT && xuid != self.registry.active_xuid,
            "Cannot delete the default or active profile"
        );
        ensure!(
            self.registry.get(xuid)?.name == confirm_name,
            "Profile name does not match"
        );
        check_profile(&self.roots, xuid)?;
        self.registry.profiles.retain(|p| p.xuid != xuid);
        let mut paths = Vec::new();
        for root in &self.roots {
            let path = root.join(xuid);
            if plain_entry(&path)?.is_some() {
                walk(&path, None)?;
                paths.push(path);
            }
        }
        let mut staged = Vec::new();
        let result = (|| {
            for path in paths {
                // Keep the original recoverable even if both the commit and rollback fail.
                let temp = tempfile::Builder::new()
                    .prefix(".delete-")
                    .tempdir_in(path.parent().unwrap())?;
                fs::rename(&path, temp.path().join(xuid))?;
                staged.push((path, temp.keep()));
            }
            self.save()
        })();
        if let Err(error) = result {
            for (path, temp) in staged {
                fs::rename(temp.join(xuid), path)
                    .context("Registry update failed. Recover the staged profile.")?;
                fs::remove_dir(temp)?;
            }
            return Err(error);
        }
        for (_, temp) in staged {
            fs::remove_dir_all(temp)
                .context("Profile removed. Could not clean up staged saves.")?;
        }
        Ok(())
    }
}

fn save_roots(data_dir: &Path) -> Result<[PathBuf; 2]> {
    let roots = [data_dir.join("saves"), data_dir.join(TITLE).join("saves")];
    for root in &roots {
        check_dirs(root)?;
    }
    Ok(roots)
}

fn check_profile(roots: &[PathBuf; 2], xuid: &str) -> Result<()> {
    for root in roots {
        check_dirs(&root.join(xuid))?;
    }
    Ok(())
}

fn read_registry(path: &Path) -> Result<(Registry, bool)> {
    if let Some(meta) = plain_entry(path)? {
        ensure!(meta.is_file(), "Expected a profile registry file");
        let registry: Registry =
            serde_json::from_reader(File::open(path)?).context("Reading save profiles")?;
        registry.validate()?;
        Ok((registry, true))
    } else {
        Ok((
            Registry {
                version: VERSION,
                active_xuid: DEFAULT.into(),
                profiles: vec![Profile {
                    xuid: DEFAULT.into(),
                    name: "Default".into(),
                }],
            },
            false,
        ))
    }
}

// Preflight the whole tree before deletion. When copying, create every
// destination exclusively and leave existing files alone.
fn walk(root: &Path, destination: Option<&Path>) -> Result<()> {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let meta = plain_entry(&path)?.context("Save entry disappeared")?;
            if let Some(to) = destination {
                let target = to.join(path.strip_prefix(root)?);
                if meta.is_dir() {
                    fs::create_dir(target)?;
                } else {
                    io::copy(&mut File::open(&path)?, &mut File::create_new(target)?)?;
                }
            }
            if meta.is_dir() {
                dirs.push(path);
            }
        }
    }
    Ok(())
}

pub fn list_profiles(data_dir: &Path) -> Result<Vec<Profile>> {
    Ok(Store::open(data_dir)?.registry.profiles)
}

pub fn create_profile(data_dir: &Path, name: &str) -> Result<Profile> {
    Store::open(data_dir)?.create(name, None)
}

pub fn duplicate_profile(data_dir: &Path, source_xuid: &str, new_name: &str) -> Result<Profile> {
    Store::open(data_dir)?.create(new_name, Some(source_xuid))
}

pub fn rename_profile(data_dir: &Path, xuid: &str, new_name: &str) -> Result<()> {
    ensure!(xuid != DEFAULT, "Cannot rename the default profile");
    let mut store = Store::open(data_dir)?;
    let profile = store
        .registry
        .profiles
        .iter_mut()
        .find(|p| p.xuid == xuid)
        .context("Unknown save profile")?;
    profile.name = new_name.into();
    store.save()
}

pub fn set_active_profile(data_dir: &Path, xuid: &str) -> Result<()> {
    let mut store = Store::open(data_dir)?;
    store.registry.get(xuid)?;
    check_profile(&store.roots, xuid)?;
    store.registry.active_xuid = xuid.into();
    store.save()
}

pub fn active_profile_env(data_dir: &Path) -> Result<[(&'static str, String); 2]> {
    // Launching without a registry must not create one or require a writable folder.
    let roots = save_roots(data_dir)?;
    let (registry, _) = read_registry(&roots[0].join("profiles.json"))?;
    let profile = registry.get(&registry.active_xuid)?;
    check_profile(&roots, &profile.xuid)?;
    Ok([
        ("LARP_USER_ID", profile.xuid.clone()),
        ("LARP_GAMERTAG", profile.gamertag().into()),
    ])
}

pub fn delete_profile(data_dir: &Path, xuid: &str, confirm_name: &str) -> Result<()> {
    Store::open(data_dir)?.delete(xuid, confirm_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const SECOND: &str = "0009000000000002";
    const THIRD: &str = "0009000000000003";
    const SLOT: &str = "00000000-0000-0000-0000-00007952987a/SARC0001/v1";

    fn seed(root: &Path, id: &str, data: &[u8]) -> PathBuf {
        let slot = root.join(id).join(SLOT);
        fs::create_dir_all(&slot).unwrap();
        fs::write(slot.join("0"), data).unwrap();
        slot.join("0")
    }

    #[test]
    fn startup_is_read_only_and_bootstrap_preserves_legacy_saves() {
        let t = tempdir().unwrap();
        let data = t.path().join("data");
        let defaults = [
            ("LARP_USER_ID", DEFAULT.into()),
            ("LARP_GAMERTAG", "Player".into()),
        ];
        assert_eq!(active_profile_env(&data).unwrap(), defaults);
        assert!(!data.exists());
        let [legacy, current] = save_roots(&data).unwrap();
        let old = seed(&legacy, DEFAULT, b"old");
        let new = seed(&current, DEFAULT, b"new");
        let list = list_profiles(&data).unwrap();
        assert_eq!(
            list,
            [Profile {
                xuid: DEFAULT.into(),
                name: "Default".into()
            }]
        );
        assert_eq!(active_profile_env(&data).unwrap(), defaults);
        assert_eq!(fs::read(old).unwrap(), b"old");
        assert_eq!(fs::read(new).unwrap(), b"new");
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(legacy.join("profiles.json")).unwrap()).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["active_xuid"], DEFAULT);
        assert!(!current.join("profiles.json").exists());
    }

    #[test]
    fn selection_and_rename_persist_without_changing_cache() {
        let t = tempdir().unwrap();
        let data = t.path();
        fs::create_dir(data.join("cache")).unwrap();
        fs::write(data.join("cache/shaders"), b"same").unwrap();
        let profile = create_profile(data, "Ava").unwrap();
        assert_eq!(profile.xuid, SECOND);
        assert_eq!(active_profile_env(data).unwrap()[0].1, DEFAULT);
        set_active_profile(data, SECOND).unwrap();
        rename_profile(data, SECOND, "Léa").unwrap();
        assert_eq!(
            active_profile_env(data).unwrap(),
            [
                ("LARP_USER_ID", SECOND.into()),
                ("LARP_GAMERTAG", "Léa".into())
            ]
        );
        assert_eq!(list_profiles(data).unwrap()[1].name, "Léa");
        assert_eq!(fs::read(data.join("cache/shaders")).unwrap(), b"same");
    }

    #[test]
    fn invalid_names_ids_and_duplicates_leave_registry_unchanged() {
        let t = tempdir().unwrap();
        let data = t.path();
        create_profile(data, "Ava").unwrap();
        let path = data.join("saves/profiles.json");
        let before = fs::read(&path).unwrap();
        for bad in [
            "",
            " ",
            ".",
            "..",
            "a..b",
            "../a",
            "a/b",
            r"a\b",
            "C:bad",
            " a",
            "a.",
            "a\0",
            "a\tb",
            "a\nb",
            "1234567890123456",
            "éééééééé",
            "DEFAULT",
        ] {
            assert!(create_profile(data, bad).is_err(), "{bad:?}");
            assert!(rename_profile(data, SECOND, bad).is_err(), "{bad:?}");
        }
        assert!(create_profile(data, "aVA").is_err());
        assert!(duplicate_profile(data, DEFAULT, "ava").is_err());
        assert!(rename_profile(data, DEFAULT, "New").is_err());
        for bad in ["../escape", "0009000000000000", THIRD] {
            assert!(set_active_profile(data, bad).is_err());
            assert!(duplicate_profile(data, bad, "Copy").is_err());
            assert!(delete_profile(data, bad, "Ava").is_err());
        }
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn allocation_skips_unregistered_trees_and_reuses_only_free_ids() {
        let t = tempdir().unwrap();
        let data = t.path();
        let [legacy, current] = save_roots(data).unwrap();
        let old = seed(&legacy, SECOND, b"legacy");
        let new = seed(&current, THIRD, b"current");
        let a = create_profile(data, "A").unwrap();
        assert_eq!(a.xuid, "0009000000000004");
        create_profile(data, "B").unwrap();
        delete_profile(data, &a.xuid, "A").unwrap();
        assert_eq!(create_profile(data, "C").unwrap().xuid, a.xuid);
        assert_eq!(fs::read(old).unwrap(), b"legacy");
        assert_eq!(fs::read(new).unwrap(), b"current");
    }

    #[test]
    fn duplicate_copies_both_trees_independently_and_leaves_other_titles_alone() {
        let t = tempdir().unwrap();
        let data = t.path();
        let roots = save_roots(data).unwrap();
        let unrelated = seed(&data.join("other/saves"), SECOND, b"unrelated");
        for (n, root) in roots.iter().enumerate() {
            seed(root, DEFAULT, &[n as u8]);
            fs::create_dir(root.join(DEFAULT).join("empty")).unwrap();
        }
        duplicate_profile(data, DEFAULT, "Copy").unwrap();
        for (n, root) in roots.iter().enumerate() {
            let copy = root.join(SECOND).join(SLOT).join("0");
            assert_eq!(fs::read(&copy).unwrap(), [n as u8]);
            assert!(root.join(SECOND).join("empty").is_dir());
            fs::write(copy, b"changed").unwrap();
            assert_eq!(
                fs::read(root.join(DEFAULT).join(SLOT).join("0")).unwrap(),
                [n as u8]
            );
        }
        delete_profile(data, SECOND, "Copy").unwrap();
        assert!(roots.iter().all(|root| !root.join(SECOND).exists()));
        assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
    }

    #[test]
    fn deletion_requires_exact_name_and_inactive_nondefault_id() {
        let t = tempdir().unwrap();
        let data = t.path();
        create_profile(data, "Ava").unwrap();
        let original = seed(&save_roots(data).unwrap()[1], SECOND, b"save");
        set_active_profile(data, SECOND).unwrap();
        assert!(delete_profile(data, DEFAULT, "Default").is_err());
        assert!(delete_profile(data, SECOND, "Ava").is_err());
        set_active_profile(data, DEFAULT).unwrap();
        for wrong in ["ava", "Ava ", ""] {
            assert!(delete_profile(data, SECOND, wrong).is_err());
        }
        assert_eq!(fs::read(&original).unwrap(), b"save");
        delete_profile(data, SECOND, "Ava").unwrap();
        assert!(!original.exists());
        assert_eq!(list_profiles(data).unwrap().len(), 1);
    }

    #[test]
    fn corrupt_or_unsupported_registry_is_never_reset() {
        let t = tempdir().unwrap();
        let data = t.path();
        create_profile(data, "Ava").unwrap();
        let path = data.join("saves/profiles.json");
        let json = fs::read_to_string(&path).unwrap();
        for bad in [
            "{".into(),
            json.replace("\"version\": 1", "\"version\": 2"),
            json.replace("Default", "Changed"),
            json.replace(SECOND, "../outside"),
            json.replace(SECOND, DEFAULT),
            json.replace("Ava", "default"),
            json.replacen(DEFAULT, THIRD, 1),
        ] {
            fs::write(&path, &bad).unwrap();
            assert!(list_profiles(data).is_err());
            assert!(active_profile_env(data).is_err());
            assert!(create_profile(data, "New").is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[test]
    fn failed_registry_commit_rolls_back_copy_and_deletion() {
        let t = tempdir().unwrap();
        let data = t.path();
        create_profile(data, "Ava").unwrap();
        let roots = save_roots(data).unwrap();
        for root in &roots {
            seed(root, SECOND, b"save");
        }
        let path = data.join("saves/profiles.json");
        let original = fs::read(&path).unwrap();
        {
            let mut store = Store::open(data).unwrap();
            store.path = data.join("saves");
            assert!(store.create("Copy", Some(SECOND)).is_err());
        }
        {
            let mut store = Store::open(data).unwrap();
            store.path = data.join("saves");
            assert!(store.delete(SECOND, "Ava").is_err());
        }
        assert_eq!(fs::read(path).unwrap(), original);
        for root in roots {
            assert!(!root.join(THIRD).exists());
            assert_eq!(
                fs::read(root.join(SECOND).join(SLOT).join("0")).unwrap(),
                b"save"
            );
        }
    }

    fn link_dir(base: &Path, link: &str, target: &str) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join(target), base.join(link)).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let result = std::process::Command::new("cmd.exe")
                .creation_flags(0x08000000)
                .current_dir(base)
                .args(["/d", "/c", "mklink", "/J", link, target])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    #[test]
    fn linked_ancestors_and_registry_roots_are_rejected() {
        let t = tempdir().unwrap();
        let base = t.path();
        let data = base.join("real/data");
        create_profile(&data, "Ava").unwrap();
        link_dir(base, "alias", "real");
        let alias = base.join("alias/data");
        assert!(delete_profile(&alias, SECOND, "Ava").is_err());
        assert!(duplicate_profile(&alias, SECOND, "Copy").is_err());
        assert!(list_profiles(&base.join("real/../real/data")).is_err());
        assert_eq!(list_profiles(&data).unwrap().len(), 2);
        for link in ["saves", TITLE] {
            let fixture = tempdir().unwrap();
            fs::create_dir(fixture.path().join("outside")).unwrap();
            link_dir(fixture.path(), link, "outside");
            assert!(create_profile(fixture.path(), "New").is_err());
            assert_eq!(
                fs::read_dir(fixture.path().join("outside"))
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[test]
    fn concurrent_creates_do_not_lose_a_profile() {
        let t = tempdir().unwrap();
        let data = t.path();
        std::thread::scope(|scope| {
            for name in ["One", "Two", "Three"] {
                scope.spawn(move || create_profile(data, name).unwrap());
            }
        });
        let list = list_profiles(data).unwrap();
        assert_eq!(list.len(), 4);
        assert_eq!(list[1].xuid, SECOND);
        assert_eq!(list[2].xuid, THIRD);
        assert_eq!(list[3].xuid, "0009000000000004");
    }

    #[test]
    fn linked_profile_roots_cannot_be_selected_or_removed() {
        for index in 0..2 {
            let t = tempdir().unwrap();
            let data = t.path();
            create_profile(data, "Ava").unwrap();
            let root = &save_roots(data).unwrap()[index];
            fs::remove_dir(root.join(SECOND)).unwrap();
            fs::create_dir(root.join("outside")).unwrap();
            link_dir(root, SECOND, "outside");
            assert!(set_active_profile(data, SECOND).is_err());
            assert!(duplicate_profile(data, SECOND, "Copy").is_err());
            assert!(delete_profile(data, SECOND, "Ava").is_err());
            assert!(root.join("outside").is_dir());
            assert_eq!(active_profile_env(data).unwrap()[0].1, DEFAULT);
        }
    }

    #[test]
    fn nested_links_in_either_tree_abort_copy_and_delete() {
        for index in 0..2 {
            let t = tempdir().unwrap();
            let data = t.path();
            create_profile(data, "Ava").unwrap();
            let roots = save_roots(data).unwrap();
            let outside = seed(&data.join("outside"), SECOND, b"private");
            let link = roots[index].join(SECOND).join("alias");
            link_dir(
                data,
                link.strip_prefix(data).unwrap().to_str().unwrap(),
                "outside",
            );
            assert!(duplicate_profile(data, SECOND, "Copy").is_err());
            assert!(delete_profile(data, SECOND, "Ava").is_err());
            assert_eq!(list_profiles(data).unwrap().len(), 2);
            assert!(roots.iter().all(|root| !root.join(THIRD).exists()));
            assert_eq!(fs::read(outside).unwrap(), b"private");
        }
    }
}
