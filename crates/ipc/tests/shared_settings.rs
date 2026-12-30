// SPDX-License-Identifier: GPL-2.0-or-later
//! Several services change the settings files of one directory.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use ruxone_ipc::chatpad::Chatpads;
use ruxone_ipc::names::NameStore;
use ruxone_ipc::trigger_rumble::TriggerRumble;
use ruxone_ipc::tuning::TuningStore;

const PROCESSES: usize = 3;
const CHANGES: usize = 25;
const DIR: &str = "RUXONE_TEST_SETTINGS_DIR";
const NUMBER: &str = "RUXONE_TEST_SETTINGS_NUMBER";
/// A controller that every process changes.
const SHARED: &str = "ffffffffffffffffffffffffffffffff";

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ruxone-shared-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn id(process: usize, change: usize) -> String {
    format!("{:032x}", process * 1000 + change)
}

/// What one service does: not a test of its own, see below.
#[test]
fn one_of_the_processes() {
    let Some(dir) = std::env::var_os(DIR).map(PathBuf::from) else {
        return;
    };
    let me: usize = std::env::var(NUMBER).unwrap().parse().unwrap();
    // Everyone has read the files before anyone changes them.
    let names = NameStore::load(&dir).unwrap();
    let tuning = TuningStore::load(&dir).unwrap();
    let triggers = TriggerRumble::load(&dir).unwrap();
    let chatpads = Chatpads::load(&dir).unwrap();
    fs::write(dir.join(format!("loaded{me}")), "").unwrap();
    let start = Instant::now();
    while !(0..PROCESSES).all(|n| dir.join(format!("loaded{n}")).exists()) {
        assert!(start.elapsed() < Duration::from_secs(20), "the others");
        std::thread::sleep(Duration::from_millis(1));
    }
    for change in 0..CHANGES {
        let id = id(me, change);
        names.set(&id, &format!("Pad {change}")).unwrap();
        let percent = u8::try_from(change + 1).unwrap();
        tuning
            .update(&id, |p| {
                p.tuning.rumble = percent;
                Ok(())
            })
            .unwrap();
        // Each has a setting of its own on this one.
        tuning
            .update(SHARED, |p| {
                match me {
                    0 => p.tuning.left.inner = percent,
                    1 => p.tuning.right.inner = percent,
                    _ => p.tuning.rumble = percent,
                }
                Ok(())
            })
            .unwrap();
        triggers.set(&id, true).unwrap();
        chatpads.set(&id, true).unwrap();
        // A pause, as between the clicks of a person.
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn three_processes_lose_nothing() {
    let dir = scratch("three");
    let children: Vec<_> = (0..PROCESSES)
        .map(|n| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "one_of_the_processes", "--nocapture"])
                .env(DIR, &dir)
                .env(NUMBER, n.to_string())
                .spawn()
                .unwrap()
        })
        .collect();
    // All of them, so that none is left running when one failed.
    let passed: Vec<_> = children
        .into_iter()
        .map(|mut child| child.wait().unwrap().success())
        .collect();
    assert_eq!(passed, [true; PROCESSES]);
    let names = NameStore::load(&dir).unwrap();
    let tuning = TuningStore::load(&dir).unwrap();
    let triggers = TriggerRumble::load(&dir).unwrap();
    let chatpads = Chatpads::load(&dir).unwrap();
    for process in 0..PROCESSES {
        for change in 0..CHANGES {
            let id = id(process, change);
            let what = format!("change {change} of process {process}");
            let name = format!("Pad {change}");
            assert_eq!(names.get(&id), Some(name), "{what}");
            assert_eq!(usize::from(tuning.get(&id).tuning.rumble), change + 1);
            assert!(triggers.get(&id) && chatpads.get(&id), "{what}");
        }
    }
    let shared = tuning.get(SHARED).tuning;
    let last = u8::try_from(CHANGES).unwrap();
    assert_eq!(
        (shared.left.inner, shared.right.inner, shared.rumble),
        (last, last, last)
    );
    let _ = fs::remove_dir_all(&dir);
}

fn lock_of(dir: &Path) -> fs::File {
    let path = dir.join("settings.lock");
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.lock().unwrap();
    file
}

/// One that hangs with the lock: a change fails and changes nothing, what is
/// no change works, and so does reading.
#[test]
fn a_lock_that_is_never_released() {
    let dir = scratch("hangs");
    let names = NameStore::load(&dir).unwrap();
    let triggers = TriggerRumble::load(&dir).unwrap();
    let chatpads = Chatpads::load(&dir).unwrap();
    let tuning = TuningStore::load(&dir).unwrap();
    let id = id(0, 0);
    names.set(&id, "Couch").unwrap();
    let held = lock_of(&dir);
    std::thread::scope(|s| {
        s.spawn(|| assert!(triggers.set(&id, true).is_err()));
        s.spawn(|| assert_eq!(chatpads.set(&id, false), Ok(())));
        s.spawn(|| {
            let change = tuning.update(&id, |p| {
                p.tuning.rumble = 5;
                Ok(())
            });
            assert!(change.unwrap_err().contains("locked"));
        });
        s.spawn(|| assert!(names.set(&id, "Desk").is_err()));
    });
    assert_eq!(names.get(&id), Some("Couch".into()));
    assert!(!triggers.get(&id));
    assert_eq!(tuning.get(&id).tuning.rumble, 100);
    assert_eq!(
        NameStore::load(&dir).unwrap().get(&id),
        Some("Couch".into()),
        "reading needs no lock"
    );
    drop(held);
    names.set(&id, "Desk").unwrap();
    let _ = fs::remove_dir_all(&dir);
}

/// A refresh neither waits for a change that waits for another service nor
/// misses what that one wrote.
#[test]
fn refresh_while_a_change_waits() {
    let dir = scratch("waits");
    let (a, b) = (id(1, 1), id(2, 2));
    let names = NameStore::load(&dir).unwrap();
    names.set(&a, "Couch").unwrap();
    let held = lock_of(&dir);
    std::thread::scope(|s| {
        let change = s.spawn(|| names.set(&a, "Sofa"));
        std::thread::sleep(Duration::from_millis(100));
        // What the other service does with the lock.
        let text = format!("ruxone controller names v1\n{a}\tCouch\n{b}\tDesk\n");
        fs::write(dir.join("new"), text).unwrap();
        fs::rename(dir.join("new"), dir.join("controller-names")).unwrap();
        let start = Instant::now();
        assert_eq!(names.refresh().unwrap(), [b.as_str()]);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!change.is_finished());
        drop(held);
        assert_eq!(change.join().unwrap(), Ok(()));
    });
    let all = (names.get(&a), names.get(&b));
    assert_eq!(all, (Some("Sofa".into()), Some("Desk".into())));
    let _ = fs::remove_dir_all(&dir);
}

/// The changes of another service arrive with a refresh, not with a change of
/// something else, so that a caller can tell which ones they were.
#[test]
fn refresh_says_what_changed() {
    let dir = scratch("refresh");
    let (a, b) = (id(1, 1), id(2, 2));
    let names = NameStore::load(&dir).unwrap();
    let chatpads = Chatpads::load(&dir).unwrap();
    let tuning = TuningStore::load(&dir).unwrap();
    NameStore::load(&dir).unwrap().set(&a, "Other").unwrap();
    Chatpads::load(&dir).unwrap().set(&a, true).unwrap();
    TuningStore::load(&dir)
        .unwrap()
        .update_settings(&a, |s| s.add("Racing"))
        .unwrap();
    names.set(&b, "Mine").unwrap();
    chatpads.set(&b, true).unwrap();
    tuning.update_settings(&b, |s| s.add("Mine")).unwrap();
    assert!(names.get(&a).is_none() && !chatpads.get(&a));
    assert_eq!(names.refresh().unwrap(), [a.as_str()]);
    assert_eq!(chatpads.refresh().unwrap(), [a.as_str()]);
    assert_eq!(tuning.refresh().unwrap(), [a.as_str()]);
    assert_eq!(
        (names.get(&a), names.get(&b)),
        (Some("Other".into()), Some("Mine".into()))
    );
    assert!(chatpads.get(&a) && chatpads.get(&b));
    assert_eq!(tuning.settings(&a).names(), ["Default", "Racing"]);
    assert!(tuning.refresh().unwrap().is_empty());
    // A newer version's file is neither taken nor written over.
    let newer = "ruxone controller names v9\n";
    fs::write(dir.join("controller-names"), newer).unwrap();
    assert!(names.refresh().is_err());
    assert!(names.set(&b, "Lost").is_err());
    assert_eq!(names.get(&b), Some("Mine".into()));
    let text = fs::read_to_string(dir.join("controller-names")).unwrap();
    assert_eq!(text, newer);
    let _ = fs::remove_dir_all(&dir);
}
