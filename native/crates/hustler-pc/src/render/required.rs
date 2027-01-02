//! Hustler drawn-list encoding, shared between recording and preflight.
//! Check only actual draws, including quad variants. The engine creates many
//! more pipelines than it draws with. Some have no usable plain pixel shader.
use super::desc::Stage;
use super::fast::Sum;
use std::hash::Hasher;

pub(super) const FILE: &str = "drawn.bin";
/// In front of the file. Behind it each pipeline: the length of the engine's description (u32), whether it was drawn with the quad mask
/// (u32), a sum of the description (u64), and the description ([`created`]). Between them, in the same form, lists of what was drawn with in the
/// minutes before ([`USED`]).
pub(super) const TAG: &[u8; 8] = b"HPCDRAW1";
pub(super) const BEFORE: usize = 16;
/// Where others say whether with the quad mask: this is a list of names, behind [`NAMES`].
pub(super) const USED: u32 = 2;
/// (No description begins like this: a version of this program that knows no such lists passes over them.)
pub(super) const NAMES: [u8; 16] = [0xff; 16];
fn sum(words: &[u8]) -> u64 {
    let mut s = Sum::default();
    s.write(words);
    s.finish()
}

pub(super) fn record(words: &[u8], kind: u32) -> Vec<u8> {
    let mut record = Vec::with_capacity(BEFORE + words.len());
    record.extend((words.len() as u32).to_le_bytes());
    record.extend(kind.to_le_bytes());
    record.extend(sum(words).to_le_bytes());
    record.extend(words);
    record
}

/// The description or list the bytes begin with, if it is whole, and what stands beside its length.
pub(super) fn one(rest: &[u8]) -> Option<(&[u8], u32)> {
    let word = |at: usize| Some(u32::from_le_bytes(rest.get(at..at + 4)?.try_into().ok()?));
    let words = rest.get(BEFORE..BEFORE.checked_add(word(0)? as usize)?)?;
    let want = u64::from_le_bytes(rest[8..BEFORE].try_into().ok()?);
    (sum(words) == want).then_some((words, word(4)?))
}

/// The programs of recorded draws that `has` does not know, each once.
pub(super) fn missing(
    data: &[u8],
    mut has: impl FnMut(u64, Stage) -> bool,
) -> Result<Vec<(Stage, u64)>, String> {
    let mut without = Vec::new();
    visit(data, |keys, quad| {
        for key in keys.chunks_exact(9) {
            let stage = match key[0] {
                0 => Stage::Vertex,
                1 if quad => Stage::Quad,
                1 => Stage::Pixel,
                5 => Stage::Compute,
                7 => Stage::Mesh,
                other => return Err(format!("Unknown drawn program stage {other}")),
            };
            let hash = u64::from_le_bytes(key[1..].try_into().expect("eight bytes"));
            if !has(hash, stage) && !without.contains(&(stage, hash)) {
                without.push((stage, hash));
            }
        }
        Ok(())
    })?;
    Ok(without)
}

/// Whether the log beside a pack says why it lacks a program: its maker could not translate that, or did not find its code. Such a line begins
/// with the program's hash, and with `, quad` if it is only about that kind (`larp_gpu::packmake::programs`).
pub(super) fn explained(log: &str, stage: Stage, hash: u64) -> bool {
    let hash = format!("{hash:016x}");
    log.lines().filter_map(|line| line.strip_prefix(&hash)).any(|why| {
        why.starts_with(": ") || (stage == Stage::Quad && why.starts_with(", quad: "))
    })
}

pub(super) fn visit(
    data: &[u8],
    mut use_keys: impl FnMut(&[u8], bool) -> Result<(), String>,
) -> Result<(), String> {
    // As in Drawn::open, recover from interruption at the last whole record.
    let Some(mut rest) = data.strip_prefix(TAG) else {
        return Ok(());
    };
    while let Some((words, kind)) = one(rest) {
        rest = &rest[BEFORE + words.len()..];
        if kind == USED && words.starts_with(&NAMES) {
            continue;
        }
        let (&count, fields) = words.split_first().ok_or("Empty drawn pipeline")?;
        let bytes = usize::from(count) * 9;
        if fields.len() <= bytes {
            return Err("Incomplete drawn program list".into());
        }
        use_keys(&fields[..bytes], kind != 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_only_programs_are_not_dependencies_and_quad_draws_need_quad_code() {
        let mut words = vec![2, 7];
        words.extend(33u64.to_le_bytes());
        words.push(1);
        words.extend(42u64.to_le_bytes());
        words.push(0);
        let mut created = b"VICPSOS1".to_vec();
        created.extend((words.len() as u32).to_le_bytes());
        created.extend(&words);
        assert!(missing(&created, |_, _| false).unwrap().is_empty());

        let mut history = TAG.to_vec();
        history.extend(record(&words, 1));
        history.extend(record(&NAMES, USED));
        history.extend(&record(&words, 0)[..9]);
        let quad = |hash, stage| matches!((hash, stage), (33, Stage::Mesh) | (42, Stage::Quad));
        assert!(missing(&history, quad).unwrap().is_empty());
        assert_eq!(
            missing(&history, |_, s| s != Stage::Quad).unwrap(),
            [(Stage::Quad, 42)]
        );

        let mut plain = TAG.to_vec();
        plain.extend(record(&words, 0));
        assert_eq!(missing(&plain, quad).unwrap(), [(Stage::Pixel, 42)]);
        assert!(missing(&plain, |_, s| s != Stage::Quad).unwrap().is_empty());
        // Drawn with twice, named once.
        plain.extend(record(&words, 1));
        assert_eq!(
            missing(&plain, |hash, _| hash != 33).unwrap(),
            [(Stage::Mesh, 33)]
        );
    }

    #[test]
    fn a_log_explains_only_the_programs_it_names() {
        let log = "part 000: 512 programs, {\"mesh\": 40}\n000000000000002a, quad: no such thing\n0000000000000021: unsupported stage Hull\n";
        assert!(explained(log, Stage::Quad, 42) && !explained(log, Stage::Pixel, 42));
        assert!(explained(log, Stage::Mesh, 33) && explained(log, Stage::Quad, 33));
        assert!(!explained(log, Stage::Mesh, 34) && !explained("", Stage::Mesh, 33));
    }
}
