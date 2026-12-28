// SPDX-License-Identifier: GPL-2.0-or-later
//! `InstallFirmware`: hands the download to `ruxone-firmware@.service`.
//!
//! The driver services have no root rights and no network, and get neither
//! for this. They ask polkit, then connect to a socket only they may open
//! and name the receiver's product ID. The unit behind it downloads the
//! file without rights and installs it as root only if it has the hash
//! pinned for that ID (`scripts/firmware-helper.sh`).

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_io::Async;

/// `ListenStream=` of `ruxone-firmware.socket`.
pub const SOCKET: &str = "/run/ruxone-firmware.sock";
/// Longer than the helper gives a download (150 s) before it answers.
const LIMIT: Duration = Duration::from_secs(4 * 60);
/// Far longer than any answer.
const ANSWER_MAX: usize = 64;

/// The socket, if the unit is there: [`crate::server::Config::firmware`] of
/// a service on the system bus.
pub fn socket() -> Option<PathBuf> {
    let path = Path::new(SOCKET);
    path.exists().then(|| path.to_owned())
}

/// Install the firmware of receiver `product_id`; an English reason if it
/// was not.
pub(crate) async fn install(socket: &Path, product_id: u16) -> Result<(), String> {
    let work = talk(socket, product_id);
    let limit = async {
        async_io::Timer::after(LIMIT).await;
        Err(std::io::ErrorKind::TimedOut.into())
    };
    let answer = futures_lite::future::or(work, limit)
        .await
        .map_err(|e| format!("the firmware installer did not answer: {e}"))?;
    verdict(&answer)
}

async fn talk(socket: &Path, product_id: u16) -> std::io::Result<Vec<u8>> {
    let stream = Async::<UnixStream>::connect(socket).await?;
    let request = format!("{product_id:04x}\n");
    let mut sent = 0;
    while sent < request.len() {
        let rest = &request.as_bytes()[sent..];
        sent += stream
            .write_with(|mut s| std::io::Write::write(&mut s, rest))
            .await?;
    }
    let mut answer = Vec::new();
    let mut buffer = [0; ANSWER_MAX];
    while answer.len() < ANSWER_MAX {
        let read = stream.read_with(|mut s| std::io::Read::read(&mut s, &mut buffer));
        match read.await {
            Ok(0) => break,
            Ok(n) => answer.extend_from_slice(&buffer[..n]),
            // Closed without reading all of the request, after the answer.
            Err(_) if !answer.is_empty() => break,
            Err(e) => return Err(e),
        }
    }
    Ok(answer)
}

/// What the helper's answer means for a person.
fn verdict(answer: &[u8]) -> Result<(), String> {
    let text = match answer.trim_ascii_end() {
        b"ok" => return Ok(()),
        b"error download" => {
            "the download from Microsoft failed; check the internet connection and try again"
        }
        b"error mismatch" => {
            "the downloaded file is not the expected firmware, so it was not installed"
        }
        b"error exists" => {
            "there is already a different firmware file for this receiver in /usr/lib/firmware; \
             remove it first"
        }
        b"error write" => "the firmware could not be written to /usr/lib/firmware",
        b"error setup" => "the driver's firmware fetcher is not installed correctly",
        _ => "the firmware installer stopped early; see journalctl -u 'ruxone-firmware@*'",
    };
    Err(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every word the helper can say has its own text.
    #[test]
    fn the_helpers_words_are_known() {
        let script = include_str!("../../../scripts/firmware-helper.sh");
        let unknown = verdict(b"error nonsense");
        let mut words = 0;
        for word in script
            .split("fail ")
            .skip(1)
            .filter_map(|rest| rest.split(' ').next())
        {
            words += 1;
            let known = verdict(format!("error {word}\n").as_bytes()) != unknown;
            // `request` can only come from a broken caller.
            assert_eq!(known, word != "request", "{word}");
        }
        assert!(words >= 10, "found {words}");
        assert_eq!(verdict(b"ok\n"), Ok(()));
        assert_eq!(verdict(b""), unknown);
    }

    #[test]
    fn the_unit_listens_there() {
        let unit = include_str!("../../../data/systemd/ruxone-firmware.socket");
        assert!(unit.contains(&format!("ListenStream={SOCKET}\n")));
        assert!(unit.contains("SocketMode=0600\n"));
    }
}
