


















const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";


const GTA_PLUS_PRODUCT: &str = "CFQ7TTC0HX8W";



const PROVIDER: larp_game::CodePatch = larp_game::CodePatch {
    name: "gta+ provider always on",
    rva: 0x19CF670,
    expect: &[0x56, 0x48, 0x83, 0xEC, 0x20, 0x81, 0x7A],
    write: &[0xB0, 0x01, 0xC3, 0x90, 0x90, 0x90, 0x90],
};



const RESET_KILL: larp_game::CodePatch = larp_game::CodePatch {
    name: "gta+ state reset kill",
    rva: 0x40EC5B8,
    expect: &[0xC6, 0x41, 0x08, 0x01],
    write: &[0x90, 0x90, 0x90, 0x90],
};




pub fn install(hash: &str, base: usize) {
    if !hash.eq_ignore_ascii_case(BUILD) {
        return;
    }
    let owned = std::env::var("LARP_OWNED").unwrap_or_default();
    if !owned.split(',').any(|id| id.trim().eq_ignore_ascii_case(GTA_PLUS_PRODUCT)) {
        return;
    }
    let mut patched = 0usize;
    for p in [PROVIDER, RESET_KILL] {
        
        match unsafe { larp_loader::patch(base + p.rva, p.expect, p.write) } {
            Ok(()) => patched += 1,
            Err(e) => tracing::warn!(
                patch = p.name,
                rva = format_args!("{:#x}", p.rva),
                "gta+ patch skipped: {e}"
            ),
        }
    }
    if patched > 0 {
        println!("gta+           patched {patched} title site(s)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_patch_lengths_match() {
        assert_eq!(PROVIDER.expect.len(), PROVIDER.write.len());
        assert_eq!(RESET_KILL.expect.len(), RESET_KILL.write.len());
    }

    #[test]
    fn build_gate() {
        assert!(BUILD.eq_ignore_ascii_case("B99F876B74D4A77F03AF5F878223B27BD647B5C35A79D5DECD9F716504239E93"));
        assert!(!BUILD.eq_ignore_ascii_case(&BUILD[..8]));
    }
}