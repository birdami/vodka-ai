//! Programs that Radeon RX 9000 cards run in the place of the pack's: what is dearest there, written by hand. Their sources, where each
//! comes from and what it saves stand in `native/shaders/by_hand`; `build.rs` compiles them.
//!
//! The pack stays as it is, so nobody's has to be made again. A program is bound what the pack's own is bound: it fits only while that is what it was
//! written for, and a wrong register would read other data and say nothing. So each stands here with the mark of that binding data, and where the pack
//! has other data the pack's own program runs.
//!
//! `LARP_NATIVE_BY_HAND=0`: none of them, `=1`: on any card that has the width of waves they ask for.
use super::compiled::{self, Name};
use super::desc::Stage;
use super::views;

struct Program {
    hash: u64,
    stage: Stage,
    bound: u64,
    code: &'static [u8],
}

macro_rules! program {
    ($stage:ident, $name:literal, $hash:literal, $bound:literal) => {
        Program {
            hash: match u64::from_str_radix($hash, 16) {
                Ok(hash) => hash,
                Err(_) => panic!("a hash"),
            },
            stage: Stage::$stage,
            bound: $bound,
            code: include_bytes!(concat!(
                env!("OUT_DIR"),
                "/",
                $hash,
                ".",
                $name,
                ".dxil"
            )),
        }
    };
}

/// By rising hash.
static PROGRAMS: [Program; 22] = [
    program!(Compute, "compute", "191ecaed66eea3b1", 0x9c3516e271b6c488),
    program!(Compute, "compute", "2561af9577c47289", 0xfa2ddbb782bf416a),
    program!(Compute, "compute", "2da4beb386509b77", 0xef707c4304f486fa),
    program!(Compute, "compute", "2dc364df5d3278b8", 0xf4e33f7ffdbc4c7c),
    program!(Compute, "compute", "2f03a2df10503cef", 0x39e791c71c4d5e4f),
    program!(Compute, "compute", "34fb51b8a0312e82", 0x7ac983e29e79ad05),
    program!(Compute, "compute", "39f0e9aeb156a61c", 0x58a1876576fb201a),
    program!(Compute, "compute", "488b12f581b37bfc", 0x68123a49aaf19e5d),
    program!(Mesh, "mesh", "4ee6e34d8e008c63", 0x162512ddb69bec70),
    program!(Compute, "compute", "71883e40620a567a", 0xb3f776e6b4f09855),
    program!(Mesh, "mesh", "792314eae4f7da77", 0x298608b66ca75e1a),
    program!(Compute, "compute", "84cab312955c0693", 0xe3a907e49f25bf78),
    program!(Compute, "compute", "8cb27ccf2d50c606", 0x9336e87bd6d16fde),
    program!(Compute, "compute", "8f9eb68d0c6dd5cf", 0xca995b1e2cdc72b3),
    program!(Compute, "compute", "93cbd0fbe56c13e3", 0x74f6d66c22d59a1d),
    program!(Compute, "compute", "940c2635dc1312f4", 0xa4849844dbba6c04),
    program!(Mesh, "mesh", "b7a81f5b96f4ca93", 0x57a0dcfc5886dcce),
    program!(Compute, "compute", "b8f3f7979d6bbc50", 0x3a94d5b232368921),
    program!(Compute, "compute", "bad01f53f53248e5", 0x5a8f6db138154a0c),
    program!(Mesh, "mesh", "ea2eadde55090b27", 0x298608b66ca75e1a),
    program!(Compute, "compute", "eae3498e6553afa8", 0x557e3b785e0faff9),
    program!(Compute, "compute", "f0c91b4d2578f5bf", 0x95b9abd4ac5b8cb7),
];

// Some of them reach the title's own views by these places (`view_heap_layout.hlsli`).
const _: () = assert!(views::TITLE == 606_782 && views::ARENA == 606_783);

/// The keyed digest behind the binding data ([`super::bindings`]): it changes with the tool, not with what is bound.
const DIGEST: usize = 32;

/// The mark of a program's binding data (FNV-1a).
fn mark(bindings: &[u8]) -> u64 {
    let of = &bindings[..bindings.len().saturating_sub(DIGEST)];
    of.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// What runs in the place of the pack's program.
pub(super) enum Instead {
    Nothing,
    This(&'static [u8]),
    /// There is one, for other binding data than the pack has.
    OtherBindings,
}

/// The fewest and the most lanes a wave may have for a program: the validation part of its container says so (`PSV0`). One number twice for a
/// program with a `WaveSize`; a driver refuses that one on a card without it.
fn lanes(code: &[u8]) -> Option<[u32; 2]> {
    let word = |at: usize| Some(u32::from_le_bytes(code.get(at..at + 4)?.try_into().ok()?));
    let parts = word(28)? as usize;
    if parts > code.len().saturating_sub(32) / 4 {
        return None;
    }
    let part = (0..parts).find_map(|n| {
        let at = word(32 + 4 * n)? as usize;
        (code.get(at..at + 4)? == b"PSV0").then_some(at + 8)
    })?;
    // (The size of the record, then 16 bytes that are each stage's own.)
    Some([word(part + 20)?, word(part + 24)?])
}

fn runs_with(code: &[u8], waves: [u32; 2]) -> bool {
    waves[1] != 0 && lanes(code).is_some_and(|[least, most]| least <= waves[1] && waves[0] <= most)
}

/// `waves`: the lanes the card's waves have, from and to.
pub(super) fn instead(hash: u64, stage: Stage, bindings: &[u8], waves: [u32; 2]) -> Instead {
    match PROGRAMS
        .binary_search_by_key(&hash, |p| p.hash)
        .ok()
        .map(|i| &PROGRAMS[i])
        .filter(|p| p.stage == stage && runs_with(p.code, waves))
    {
        None => Instead::Nothing,
        Some(p) if p.bound == mark(bindings) => Instead::This(p.code),
        Some(_) => Instead::OtherBindings,
    }
}

/// Whether they run on a card, `asked` being what the switch says.
fn wanted(asked: Option<&str>, rx_9000: bool) -> bool {
    match asked.map(str::trim) {
        Some("0" | "off") => false,
        Some("1" | "on") => true,
        _ => rx_9000,
    }
}

fn enabled(rx_9000: bool) -> bool {
    wanted(std::env::var("LARP_NATIVE_BY_HAND").ok().as_deref(), rx_9000)
}

fn named(key: Name, on: bool) -> Name {
    if !on {
        return key;
    }
    PROGRAMS.iter().fold(key, |key, p| {
        [&p.hash.to_le_bytes()[..], &p.bound.to_le_bytes(), p.code].iter().fold(key, |key, part| compiled::name(key, part))
    })
}

/// The name of what was compiled ahead of play, with these programs in it: where they changed, or are switched on or off, it is looked through once
/// more. (Before there is a device nobody knows its waves; which programs they leave out does not matter here.)
pub(super) fn warmup_key(key: Name, rx_9000: bool) -> Name {
    named(key, enabled(rx_9000))
}

/// The waves of the card if the programs run there, else noughts.
pub(super) fn supported(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> [u32; 2] {
    let on = enabled(super::card::is_rx_9000());
    tracing::info!("PC renderer: programs by hand in the place of the pack's (LARP_NATIVE_BY_HAND): {}", if on { "on" } else { "off" });
    if on { super::card::wave_limits(device) } else { [0, 0] }
}

#[cfg(test)]
mod tests {
    use super::super::pack::{Pack, tests::real};
    use super::*;

    #[test]
    fn they_are_in_order_and_whole() {
        assert!(PROGRAMS.windows(2).all(|p| p[0].hash < p[1].hash));
        for p in &PROGRAMS {
            // (A DXIL container says how long it is.)
            assert!(
                p.code.starts_with(b"DXBC")
                    && p.code[24..28] == (p.code.len() as u32).to_le_bytes(),
                "{:016x}",
                p.hash
            );
        }
    }

    #[test]
    fn a_program_runs_only_where_the_card_has_its_waves() {
        for p in &PROGRAMS {
            let [least, most] = lanes(p.code).expect("a program says its lanes");
            assert!((least, most) == (32, 32) || (least, most) == (64, 64) || (least, most) == (0, u32::MAX), "{:016x}: {least} {most}", p.hash);
            for waves in [[0, 0], [32, 32], [64, 64], [32, 64]] {
                let runs = matches!(instead(p.hash, p.stage, &[7; 64], waves), Instead::OtherBindings);
                assert_eq!(runs, waves[1] != 0 && (least == 0 || waves.contains(&least)), "{:016x} {waves:?}", p.hash);
            }
        }
        // `[WaveSize(32)]`.
        assert_eq!(lanes(PROGRAMS.iter().find(|p| p.hash == 0x39f0_e9ae_b156_a61c).unwrap().code), Some([32, 32]));
    }

    /// A container with nothing in it but the part that says the lanes.
    fn container(parts: u32, lanes: [u32; 2]) -> Vec<u8> {
        let mut code = vec![0; 28];
        code.extend(parts.to_le_bytes());
        code.extend(36u32.to_le_bytes());
        code.extend(b"PSV0");
        code.extend([0; 24]);
        code.extend(lanes.iter().flat_map(|n| n.to_le_bytes()));
        code
    }

    #[test]
    fn the_lanes_are_read_only_from_a_whole_container() {
        let wide = container(1, [64, 64]);
        assert_eq!(lanes(&wide), Some([64, 64]));
        // NVIDIA's cards do not have waves of 64.
        assert!(!runs_with(&wide, [32, 32]) && runs_with(&wide, [32, 64]) && !runs_with(&wide, [0, 0]));
        // More parts than there is room for: refused before any is looked at.
        let room = (wide.len() as u32 - 32) / 4;
        for parts in [room + 1, u32::MAX] {
            assert_eq!(lanes(&container(parts, [64, 64])), None);
        }
        assert_eq!(lanes(&container(0, [64, 64])), None);
        for n in 0..wide.len() {
            assert_eq!(lanes(&wide[..n]), None, "{n}");
        }
        assert!(lanes(&[0xff; 64]).is_none());
    }

    #[test]
    fn what_was_compiled_ahead_is_another_with_them() {
        assert_eq!(named(compiled::NAMELESS, false), compiled::NAMELESS);
        assert_ne!(named(compiled::NAMELESS, true), compiled::NAMELESS);
    }

    #[test]
    fn a_program_runs_only_with_the_bindings_it_was_written_for() {
        let p = &PROGRAMS[0];
        assert!(matches!(
            instead(p.hash, p.stage, &[7; 64], [32, 64]),
            Instead::OtherBindings
        ));
        assert!(matches!(
            instead(p.hash, Stage::Pixel, &[7; 64], [32, 64]),
            Instead::Nothing
        ));
        assert!(matches!(
            instead(p.hash ^ 1, p.stage, &[7; 64], [32, 64]),
            Instead::Nothing
        ));
        // The digest does not count, everything before it does.
        assert_eq!(
            mark(&[[1; 32], [2; 32]].concat()),
            mark(&[[1; 32], [3; 32]].concat())
        );
        assert_ne!(
            mark(&[[1; 32], [2; 32]].concat()),
            mark(&[[4; 32], [2; 32]].concat())
        );
        assert_eq!(mark(&[]), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn they_run_on_rx_9000_cards_and_where_they_are_asked_for() {
        assert!(wanted(None, true) && !wanted(None, false));
        assert!(!wanted(Some("0"), true) && !wanted(Some(" off"), true));
        assert!(wanted(Some("1"), false) && wanted(Some("on"), false));
        assert!(wanted(Some(""), true) && !wanted(Some(""), false));
    }

    #[test]
    #[ignore = "needs a pack (`HUSTLER_TEST_PACK=<render.pack>`)"]
    fn they_all_fit_the_pack() {
        let (plain, by_hand) = (
            Pack::open(&real()).unwrap(),
            Pack::open(&real()).unwrap().with_by_hand([32, 64]),
        );
        let mut unfit = Vec::new();
        for p in &PROGRAMS {
            let [was, is] = [&plain, &by_hand].map(|pack| pack.program(p.hash, p.stage).unwrap());
            assert_eq!(was.bindings, is.bindings);
            if is.code[..] != *p.code || was.code[..] == *p.code {
                unfit.push(format!("{:016x}", p.hash));
            }
        }
        assert!(
            unfit.is_empty(),
            "the pack has other bindings for {}",
            unfit.join(", ")
        );
    }
}
