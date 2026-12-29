// SPDX-License-Identifier: GPL-2.0-or-later
use std::process::Command;

#[test]
fn says_its_version() -> std::io::Result<()> {
    for option in ["--version", "-V"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ruxoned"))
            .arg(option)
            .output()?;
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            concat!("ruxoned ", env!("CARGO_PKG_VERSION"), "\n")
        );
    }
    Ok(())
}
