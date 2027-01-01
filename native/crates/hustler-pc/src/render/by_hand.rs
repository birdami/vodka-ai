//! Programs that Radeon RX 9000 and NVIDIA cards run in the place of the pack's: what is dearest there, written by hand. Their sources, where each
//! comes from and what it saves stand in `native/shaders/by_hand`; `build.rs` compiles them.
//!
//! The pack stays as it is, so nobody's has to be made again. A program is bound what the pack's own is bound: it fits only while that is what it was
//! written for, and a wrong register would read other data and say nothing. So each stands here with the mark of that binding data, and where the pack
//! has other data the pack's own program runs.
//!
//! Radeon and NVIDIA keep separate program lists so adding or tuning a program for one card does not change warm-up or play on the other.
//! `LARP_NATIVE_BY_HAND=0`: none of them, `=1`: the selected card's list on any card that has the width of waves they ask for.
use super::compiled::{self, Name};
use super::desc::Stage;
use super::views;

/// Which card's hand-written program list is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Card {
    Radeon,
    Nvidia,
}

/// Selected hand-written program list and the device's wave limits (`card: None` or `[0, 0]` = off).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Selected {
    pub(super) card: Option<Card>,
    pub(super) waves: [u32; 2],
}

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
    ($stage:ident, $name:literal, $hash:literal, $variant:literal, $bound:literal) => {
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
                ".",
                $variant,
                ".dxil"
            )),
        }
    };
}

/// Radeon RX 9000 list, by rising hash.
static RADEON: [Program; 20] = [
    program!(Compute, "compute", "191ecaed66eea3b1", 0x9c3516e271b6c488),
    program!(Compute, "compute", "2da4beb386509b77", 0xef707c4304f486fa),
    program!(Compute, "compute", "2dc364df5d3278b8", 0xf4e33f7ffdbc4c7c),
    program!(Compute, "compute", "2f03a2df10503cef", 0x39e791c71c4d5e4f),
    program!(Compute, "compute", "34fb51b8a0312e82", 0x7ac983e29e79ad05),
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

/// NVIDIA list, by rising hash (`4ee6e34d8e008c63` and `b7a81f5b96f4ca93` stay on the pack version).
static NVIDIA: [Program; 20] = [
    program!(Compute, "compute", "191ecaed66eea3b1", 0x9c3516e271b6c488),
    program!(Compute, "compute", "2561af9577c47289", 0xfa2ddbb782bf416a),
    program!(Compute, "compute", "2da4beb386509b77", 0xef707c4304f486fa),
    program!(Compute, "compute", "2dc364df5d3278b8", 0xf4e33f7ffdbc4c7c),
    program!(Compute, "compute", "2f03a2df10503cef", 0x39e791c71c4d5e4f),
    program!(Compute, "compute", "34fb51b8a0312e82", 0x7ac983e29e79ad05),
    program!(Compute, "compute", "488b12f581b37bfc", 0x68123a49aaf19e5d),
    program!(Compute, "compute", "71883e40620a567a", 0xb3f776e6b4f09855),
    program!(Mesh, "mesh", "792314eae4f7da77", "z", 0x197c2b62daf898ee),
    program!(Compute, "compute", "84cab312955c0693", 0xe3a907e49f25bf78),
    program!(Compute, "compute", "8cb27ccf2d50c606", 0x9336e87bd6d16fde),
    program!(Compute, "compute", "8f9eb68d0c6dd5cf", 0xca995b1e2cdc72b3),
    program!(Compute, "compute", "93cbd0fbe56c13e3", 0x74f6d66c22d59a1d),
    program!(Compute, "compute", "940c2635dc1312f4", 0xa4849844dbba6c04),
    program!(Compute, "compute", "ab5455fc6abb804f", 0x2138b5c4891906c6),
    program!(Compute, "compute", "b8f3f7979d6bbc50", 0x3a94d5b232368921),
    program!(Compute, "compute", "bad01f53f53248e5", 0x5a8f6db138154a0c),
    program!(Mesh, "mesh", "ea2eadde55090b27", "z", 0x197c2b62daf898ee),
    program!(Compute, "compute", "eae3498e6553afa8", 0x557e3b785e0faff9),
    program!(Compute, "compute", "f0c91b4d2578f5bf", 0x95b9abd4ac5b8cb7),
];

fn programs(card: Card) -> &'static [Program] {
    match card {
        Card::Radeon => &RADEON,
        Card::Nvidia => &NVIDIA,
    }
}

// Some of them reach the title's own views by these places (`view_heap_layout.hlsli`).
const _: () = assert!(views::TITLE == 606_782 && views::ARENA == 606_783);

/// The keyed digest behind the binding data ([`super::bindings`]): it changes with the tool, not with what is bound.
const DIGEST: usize = 32;

/// Locate the 8-byte Wave64-in-Wave32 `lds_meetings` log counter inside a `VSH5` binding blob.
/// `super::bindings::Bindings::read` ignores these two words; on Wave64 packs (RDNA 4) they are
/// always zero, while on Wave32 packs (NVIDIA) they are non-zero for wave-emulated compute shaders
/// whose actual bindings are otherwise identical.
fn vsh5_lds_meetings_offset(of: &[u8]) -> Option<usize> {
    if !of.starts_with(b"VSH5") {
        return None;
    }
    let mut pos = 4usize;
    let word = |at: &mut usize| -> Option<usize> {
        let end = at.checked_add(4)?;
        let v = u32::from_le_bytes(of.get(*at..end)?.try_into().ok()?) as usize;
        *at = end;
        Some(v)
    };
    let skip_bytes = |at: &mut usize| -> Option<()> {
        let n = word(at)?;
        *at = at.checked_add(n)?;
        (*at <= of.len()).then_some(())
    };
    let skip_rows = |at: &mut usize, cols: usize| -> Option<()> {
        let n = word(at)?;
        let bytes = n.checked_mul(cols)?.checked_mul(4)?;
        *at = at.checked_add(bytes)?;
        (*at <= of.len()).then_some(())
    };
    word(&mut pos)?; // stage
    skip_bytes(&mut pos)?; // code
    skip_rows(&mut pos, 4)?; // user_data
    skip_rows(&mut pos, 4)?; // console_samplers
    skip_rows(&mut pos, 10)?; // static_samplers
    skip_bytes(&mut pos)?; // root_cbvs
    skip_bytes(&mut pos)?; // root_srvs
    skip_bytes(&mut pos)?; // root_uavs
    skip_rows(&mut pos, 5)?; // root_const_views
    skip_rows(&mut pos, 2)?; // halves
    word(&mut pos)?; // half_accesses
    // Next 8 bytes are `lds_meetings: [u32; 2]`.
    (pos.checked_add(8)? <= of.len()).then_some(pos)
}

/// The mark of a program's binding data (FNV-1a), normalizing the log-only `lds_meetings` words
/// to zero so Wave32 and Wave64 packs with identical bindings produce the same mark.
fn mark(bindings: &[u8]) -> u64 {
    let of = &bindings[..bindings.len().saturating_sub(DIGEST)];
    let zero_at = vsh5_lds_meetings_offset(of);
    of.iter().enumerate().fold(0xcbf2_9ce4_8422_2325, |h, (i, &b)| {
        let byte = if zero_at.is_some_and(|at| (at..at + 8).contains(&i)) { 0 } else { b };
        (h ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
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
pub(super) fn instead(card: Card, hash: u64, stage: Stage, bindings: &[u8], waves: [u32; 2]) -> Instead {
    let list = programs(card);
    let Some(p) = list
        .binary_search_by_key(&hash, |p| p.hash)
        .ok()
        .map(|i| &list[i])
        .filter(|p| p.stage == stage)
    else {
        return Instead::Nothing;
    };
    if !runs_with(p.code, waves) {
        return Instead::Nothing;
    }
    if p.bound == mark(bindings) {
        Instead::This(p.code)
    } else {
        Instead::OtherBindings
    }
}

/// Whether they run on a card, `asked` being what the switch says.
fn wanted(asked: Option<&str>, default_on: bool) -> bool {
    match asked.map(str::trim) {
        Some("0" | "off") => false,
        Some("1" | "on") => true,
        _ => default_on,
    }
}

/// Which card's list runs, shared by both warm-up and play. `LARP_NATIVE_BY_HAND=1` stays within
/// the selected card's list.
fn selected_card(asked: Option<&str>, amd: bool, default_on: bool) -> Option<Card> {
    wanted(asked, default_on).then_some(if amd { Card::Radeon } else { Card::Nvidia })
}

fn active_card(amd: bool, default_on: bool) -> Option<Card> {
    selected_card(std::env::var("LARP_NATIVE_BY_HAND").ok().as_deref(), amd, default_on)
}

fn named_of(key: Name, list: &[Program]) -> Name {
    list.iter().fold(key, |key, p| {
        [&p.hash.to_le_bytes()[..], &p.bound.to_le_bytes(), p.code]
            .iter()
            .fold(key, |key, part| compiled::name(key, part))
    })
}

fn named(key: Name, card: Option<Card>) -> Name {
    match card {
        Some(card) => named_of(key, programs(card)),
        None => key,
    }
}

/// The name of what was compiled ahead of play, with the selected card's programs in it: where that
/// list changed, or is switched on or off, it is looked through once more. (Before there is a device
/// nobody knows its waves; which programs they leave out does not matter here.)
pub(super) fn warmup_key(key: Name, amd: bool, default_on: bool) -> Name {
    named(key, active_card(amd, default_on))
}

/// The selected card's list and wave limits if the programs run there, else off.
pub(super) fn supported(device: &windows::Win32::Graphics::Direct3D12::ID3D12Device) -> Selected {
    let card = active_card(super::card::is_amd(), super::card::is_rx_9000() || super::card::is_nvidia());
    tracing::info!(
        "PC renderer: programs by hand in the place of the pack's (LARP_NATIVE_BY_HAND): {}",
        match card {
            Some(Card::Radeon) => "on (radeon)",
            Some(Card::Nvidia) => "on (nvidia)",
            None => "off",
        }
    );
    match card {
        Some(card) => Selected { card: Some(card), waves: super::card::wave_limits(device) },
        None => Selected::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::pack::{Pack, tests::real};
    use super::*;

    #[test]
    fn they_are_in_order_and_whole() {
        for card in [Card::Radeon, Card::Nvidia] {
            let list = programs(card);
            assert!(list.windows(2).all(|p| p[0].hash < p[1].hash), "{card:?}");
            for p in list {
                // (A DXIL container says how long it is.)
                assert!(
                    p.code.starts_with(b"DXBC")
                        && p.code[24..28] == (p.code.len() as u32).to_le_bytes(),
                    "{card:?} {:016x}",
                    p.hash
                );
            }
        }
    }

    #[test]
    fn a_program_runs_only_where_the_card_has_its_waves() {
        for card in [Card::Radeon, Card::Nvidia] {
            for p in programs(card) {
                let [least, most] = lanes(p.code).expect("a program says its lanes");
                assert!(
                    (least, most) == (32, 32) || (least, most) == (64, 64) || (least, most) == (0, u32::MAX),
                    "{card:?} {:016x}: {least} {most}",
                    p.hash
                );
                for waves in [[0, 0], [32, 32], [64, 64], [32, 64]] {
                    let runs = matches!(instead(card, p.hash, p.stage, &[7; 64], waves), Instead::OtherBindings);
                    assert_eq!(runs, waves[1] != 0 && (least == 0 || waves.contains(&least)), "{card:?} {:016x} {waves:?}", p.hash);
                }
            }
        }
        // `[WaveSize(32)]`.
        assert_eq!(lanes(RADEON.iter().find(|p| p.hash == 0x2da4_beb3_8650_9b77).unwrap().code), Some([32, 32]));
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
        assert_eq!(named(compiled::NAMELESS, None), compiled::NAMELESS);
        assert_ne!(named(compiled::NAMELESS, Some(Card::Radeon)), compiled::NAMELESS);
        assert_ne!(named(compiled::NAMELESS, Some(Card::Nvidia)), compiled::NAMELESS);
        // Radeon and NVIDIA keep separate warm-up keys because their program lists differ.
        assert_ne!(named(compiled::NAMELESS, Some(Card::Radeon)), named(compiled::NAMELESS, Some(Card::Nvidia)));
        // Changing one list changes its own key while leaving the other card's key untouched.
        let a = [Program { hash: 1, stage: Stage::Mesh, bound: 2, code: b"a" }];
        let b = [Program { hash: 1, stage: Stage::Mesh, bound: 2, code: b"b" }];
        assert_ne!(named_of(compiled::NAMELESS, &a), named_of(compiled::NAMELESS, &b));
    }

    #[test]
    fn a_program_runs_only_with_the_bindings_it_was_written_for() {
        let p = &RADEON[0];
        assert!(matches!(
            instead(Card::Radeon, p.hash, p.stage, &[7; 64], [32, 64]),
            Instead::OtherBindings
        ));
        assert!(matches!(
            instead(Card::Radeon, p.hash, Stage::Pixel, &[7; 64], [32, 64]),
            Instead::Nothing
        ));
        assert!(matches!(
            instead(Card::Radeon, p.hash ^ 1, p.stage, &[7; 64], [32, 64]),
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
    fn mark_normalizes_vsh5_lds_meetings_only() {
        // Exercise non-empty VSH5 sections produced by `bindings::tests::full()`.
        let mut full = super::super::bindings::tests::full().written();
        let body_len = full.len() - DIGEST;
        let lds_off = vsh5_lds_meetings_offset(&full[..body_len]).expect("valid full VSH5");

        let wave64_mark = mark(&full);
        let mut wave32 = full.clone();
        wave32[lds_off..lds_off + 4].copy_from_slice(&5u32.to_le_bytes());
        wave32[lds_off + 4..lds_off + 8].copy_from_slice(&22u32.to_le_bytes());
        assert_eq!(mark(&wave32), wave64_mark);

        // Mutating a byte before or after lds_meetings must still change the mark.
        let mut before = wave32.clone();
        before[lds_off - 4] ^= 1;
        assert_ne!(mark(&before), wave64_mark);
        let mut after = wave32.clone();
        after[lds_off + 8] ^= 1;
        assert_ne!(mark(&after), wave64_mark);

        // Non-VSH5, short, and every truncated prefix up to lds_off + 8 must return None.
        assert_eq!(vsh5_lds_meetings_offset(&[]), None);
        assert_eq!(vsh5_lds_meetings_offset(b"VSH"), None);
        full[3] = b'4';
        assert_eq!(vsh5_lds_meetings_offset(&full[..body_len]), None);
        full[3] = b'5';
        for len in 0..lds_off + 8 {
            assert_eq!(vsh5_lds_meetings_offset(&full[..len]), None, "len={len}");
        }

        // Overflowing byte/row counts must safely return None without panicking.
        let mut bad_bytes = b"VSH5".to_vec();
        bad_bytes.extend_from_slice(&7u32.to_le_bytes());
        bad_bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(vsh5_lds_meetings_offset(&bad_bytes), None);

        let mut bad_rows = b"VSH5".to_vec();
        bad_rows.extend_from_slice(&7u32.to_le_bytes());
        bad_rows.extend_from_slice(&0u32.to_le_bytes()); // empty code
        bad_rows.extend_from_slice(&u32::MAX.to_le_bytes()); // overflowing user_data row count
        assert_eq!(vsh5_lds_meetings_offset(&bad_rows), None);
    }

    #[test]
    fn card_lists_are_separate_and_switch_stays_within_selected_card() {
        // Radeon has 4 mesh programs; NVIDIA keeps 4ee6e34d and b7a81f5b on the pack version.
        assert_eq!(RADEON.iter().filter(|p| p.stage == Stage::Mesh).count(), 4);
        let nv_meshes: Vec<_> = NVIDIA.iter().filter(|p| p.stage == Stage::Mesh).collect();
        assert_eq!(nv_meshes.len(), 2);
        for skipped in [0x4ee6_e34d_8e00_8c63u64, 0xb7a8_1f5b_96f4_ca93u64] {
            assert!(matches!(instead(Card::Nvidia, skipped, Stage::Mesh, &[7; 64], [32, 32]), Instead::Nothing));
            assert!(matches!(instead(Card::Radeon, skipped, Stage::Mesh, &[7; 64], [32, 64]), Instead::OtherBindings));
        }
        // The two NVIDIA mesh programs use distinct USER_ZERO marks and `.z.dxil` bytecode from Radeon.
        for nv in nv_meshes {
            let amd = RADEON.iter().find(|p| p.hash == nv.hash && p.stage == Stage::Mesh).unwrap();
            assert_ne!(nv.bound, amd.bound, "{:016x}", nv.hash);
            assert_ne!(nv.code, amd.code, "{:016x}", nv.hash);
        }
        // LARP_NATIVE_BY_HAND=1 selects the card's own list; =0 turns it off.
        assert_eq!(selected_card(None, true, true), Some(Card::Radeon));
        assert_eq!(selected_card(None, true, false), None);
        assert_eq!(selected_card(Some("1"), true, false), Some(Card::Radeon));
        assert_eq!(selected_card(Some("0"), true, true), None);
        assert_eq!(selected_card(None, false, true), Some(Card::Nvidia));
        assert_eq!(selected_card(None, false, false), None);
        assert_eq!(selected_card(Some("1"), false, false), Some(Card::Nvidia));
        assert_eq!(selected_card(Some("0"), false, true), None);
    }

    #[test]
    fn they_run_on_supported_cards_and_where_asked_for() {
        assert!(wanted(None, true) && !wanted(None, false));
        assert!(!wanted(Some("0"), true) && !wanted(Some(" off"), true));
        assert!(wanted(Some("1"), false) && wanted(Some("on"), false));
        assert!(wanted(Some(""), true) && !wanted(Some(""), false));
    }

    #[test]
    #[ignore = "needs a pack (`HUSTLER_TEST_PACK=<render.pack>`)"]
    fn they_all_fit_the_pack() {
        let plain = Pack::open(&real()).unwrap();
        // Detect whether the pack was translated with USER_ZERO (NVIDIA) or without (Radeon).
        let nv_mesh = NVIDIA.iter().find(|p| p.hash == 0x7923_14ea_e4f7_da77).unwrap();
        let nv_probe = Pack::open(&real())
            .unwrap()
            .with_by_hand(Selected { card: Some(Card::Nvidia), waves: [32, 32] });
        let (card, waves) = if nv_probe.program(nv_mesh.hash, Stage::Mesh).unwrap().code[..] == *nv_mesh.code {
            (Card::Nvidia, [32, 32])
        } else {
            (Card::Radeon, [32, 64])
        };
        let by_hand = Pack::open(&real())
            .unwrap()
            .with_by_hand(Selected { card: Some(card), waves });
        let mut unfit = Vec::new();
        for p in programs(card) {
            let [was, is] = [&plain, &by_hand].map(|pack| pack.program(p.hash, p.stage).unwrap());
            assert_eq!(was.bindings, is.bindings);
            if is.code[..] != *p.code || was.code[..] == *p.code {
                unfit.push(format!("{:016x}", p.hash));
            }
        }
        assert!(
            unfit.is_empty(),
            "the {card:?} pack has other bindings for {}",
            unfit.join(", ")
        );
    }
}
