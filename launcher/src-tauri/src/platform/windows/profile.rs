use super::command;
use crate::process::Output;
use std::{path::Path, process::Command};
pub(crate) fn ps_single_quote(text: &str) -> String {
    // PowerShell reads U+2018, U+2019, U+201A and U+201B as a single quote too.
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        quoted.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

/// A declined UAC prompt exits 1223 (ERROR_CANCELLED), not `exit $null` (0).
#[cfg(windows)]
pub(crate) fn run_nvprofile_elevated(exe: &Path, root: &Path) -> bool {
    elevate_profile(exe, root, None)
}

fn elevate_profile(exe: &Path, root: &Path, preset: Option<&str>) -> bool {
    // Only literal tokens are allowed in the elevated command.
    let arguments = match preset {
        None => "'nvprofile'".to_owned(),
        Some(p @ ("A" | "B" | "C" | "off")) => format!("'nvprofile','--fg-preset','{p}'"),
        _ => return false,
    };
    let script = format!(
        "try {{ $p = Start-Process -FilePath {} -ArgumentList {arguments} -WorkingDirectory {} -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ErrorAction Stop }} catch {{ exit 1223 }}; if (-not $p) {{ exit 1223 }}; exit $p.ExitCode",
        ps_single_quote(&exe.to_string_lossy()),
        ps_single_quote(&root.to_string_lossy()),
    );
    command("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .status()
        .is_ok_and(|s| s.success() || (preset.is_none() && s.code() == Some(3)))
}

pub(crate) fn nvprofile_probe(gpu: Option<&str>, exe: &Path, root: &Path) -> Option<Command> {
    if !gpu.is_some_and(|name| name.to_ascii_lowercase().contains("nvidia")) || !exe.is_file() {
        return None;
    }
    let mut probe = command(exe);
    probe.current_dir(root).arg("nvprofile");
    Some(probe)
}

/// Silently ensures the NVIDIA driver shader-heap profile (and any requested FG
/// preset) is registered for `vodka-continued.exe` before launching Play; prompts
/// UAC once only when exit code 2 (or 4 when an FG preset is requested; older
/// cores return 2 for unknown flags) indicates administrator privileges are needed.
pub(crate) fn ensure_nvprofile(exe: &Path, root: &Path, output: &mut Output, preset: Option<&str>) {
    let Some(mut probe) = nvprofile_probe(crate::hardware::detect().gpu.as_deref(), exe, root)
    else {
        return;
    };
    if let Some(value) = preset {
        probe.args(["--fg-preset", value]);
        output.note(format!("Requesting DLSS FG driver profile override: {value}"));
    }
    let Ok(status) = probe.status() else {
        output.note("Could not run the NVIDIA profile helper.");
        return;
    };
    if status.code() == Some(if preset.is_some() { 4 } else { 2 }) {
        output.message("Applying NVIDIA driver profile (UAC prompt)…");
        output.note("NVIDIA driver profile changes need administrator approval.");
        if elevate_profile(exe, root, preset) {
            output.note("NVIDIA driver profile applied.");
        } else {
            output.note("Skipped NVIDIA driver profile changes (elevation canceled or failed); continuing launch.");
        }
    } else if preset.is_some() && !status.success() {
        output.note("The NVIDIA profile helper could not apply the requested DLSS FG preset.");
    }
}
