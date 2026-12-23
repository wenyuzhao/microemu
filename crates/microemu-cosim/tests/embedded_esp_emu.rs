use microemu_cosim::{embedded_esp_emu_path, has_embedded_esp_emu, resolve_esp_emu_bin};
use std::path::Path;
use std::process::Command;

#[test]
fn embedded_esp_emu_extracts_and_runs_version() {
    assert!(
        has_embedded_esp_emu(),
        "expected esp-emu to be embedded at build time"
    );

    let extracted = embedded_esp_emu_path().expect("extract embedded esp-emu");
    assert!(
        extracted.is_file(),
        "extracted esp-emu path does not exist: {}",
        extracted.display()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&extracted)
            .expect("stat extracted esp-emu")
            .permissions()
            .mode();
        assert_ne!(
            mode & 0o111,
            0,
            "extracted esp-emu is not executable (mode={mode:o})"
        );
    }

    // Calling resolve_esp_emu_bin with None or default "esp-emu" resolves to the extracted binary.
    assert_eq!(resolve_esp_emu_bin(None).expect("resolve None"), extracted);
    assert_eq!(
        resolve_esp_emu_bin(Some(Path::new("esp-emu"))).expect("resolve default"),
        extracted
    );

    let output = Command::new(&extracted)
        .arg("--version")
        .output()
        .expect("run extracted esp-emu --version");
    assert!(
        output.status.success(),
        "esp-emu --version exited with {}: stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("esp-emu"),
        "expected version output to mention esp-emu, got: {combined}"
    );
}
