// SPDX-License-Identifier: GPL-2.0-or-later
//! Status lines nobody reads any more (`ruxone-usd 2>&1 | head`) must not
//! end the driver, which would leave the receiver's radio on.
#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use ruxone_session::log::{Console, Log, shared};
use ruxone_session::{notice, say};

const CHILD: &str = "RUXONE_TEST_CLOSED_OUTPUT";

#[test]
fn a_status_line_nobody_reads_is_no_panic() {
    if std::env::var_os(CHILD).is_some() {
        println!("ready");
        // Wait until the other process closed its ends.
        std::io::stdin().read_line(&mut String::new()).unwrap();
        let status = shared(Log::discard().with_console(Console::Status));
        notice!(status, "line");
        let dev = shared(Log::discard().with_console(Console::Dev));
        say!(dev, "line");
        // The test harness itself would fail on the closed stdout.
        std::process::exit(0);
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture"])
        .arg("a_status_line_nobody_reads_is_no_panic")
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("ready") {
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
    }
    drop(output);
    drop(child.stderr.take());
    // Closes stdin as well.
    assert!(child.wait().unwrap().success());
}
