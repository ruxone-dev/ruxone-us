// SPDX-License-Identifier: GPL-2.0-or-later
//! Damaged settings files: a service may ignore them or parts of them, but
//! must start.
#![allow(clippy::unwrap_used)]

use ruxone_fixtures::random::{Random, check};
use ruxone_ipc::chatpad::Chatpads;
use ruxone_ipc::idle::IdleSetting;
use ruxone_ipc::names::NameStore;
use ruxone_ipc::trigger_rumble::TriggerRumble;
use ruxone_ipc::tuning::TuningStore;
use ruxone_ipc::wake::WakeSetting;

const ID: &str = "0123456789abcdef0123456789abcdef";
/// The pieces settings files are made of.
const PIECES: [&str; 33] = [
    "active=1",
    "active=0",
    "active=99",
    "guide-mode=1",
    "profile-button=view",
    "guide-brightness=20",
    "name=Default",
    "name=%41%",
    "name=%c3%28",
    "name=%é",
    "left-inner=10",
    "left-outer=255",
    "right-trigger-start=100",
    "right-trigger-end=0",
    "left-curve=",
    "right-curve-strength=101",
    "left-invert-y=on",
    "swap-sticks=on",
    "map-a=b",
    "map-a=off",
    "map-=",
    "=",
    "\t",
    "\t",
    " ",
    "\n",
    "\n",
    "\0",
    "on",
    "off",
    "15",
    "99999999999999999999",
    ID,
];

#[test]
fn settings_files() {
    let dir = std::env::temp_dir().join(format!("ruxone-random-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = [
        "controller-names",
        "controller-tuning",
        "controller-trigger-rumble",
        "controller-chatpad",
        "controller-wake",
        "idle-power-off",
    ];
    let mut seeds = vec![Vec::new()];
    for (header, line) in [
        ("ruxone controller names v1", "Pad one"),
        ("ruxone controller tuning v1", "left-inner=10 guide-mode=1"),
        (
            "ruxone controller tuning v2",
            "active=1\tname=Default left-inner=5\tname=Car%20two rumble=10",
        ),
        ("ruxone trigger rumble v1", ""),
        ("ruxone chatpads v1", ""),
    ] {
        seeds.push(format!("{header}\n{ID}\t{line}\n").into_bytes());
        seeds.push(format!("{header}\n{ID}\n").into_bytes());
    }
    let mut random = Random::new(31);
    let mut profiles = 0;
    let mut round = 0;
    check(30, &seeds, |data| {
        // Files are slow; one input in ten is enough.
        round += 1;
        if round % 10 != 0 {
            return;
        }
        let mut data = data.to_vec();
        for _ in 0..random.below(12) {
            data.extend_from_slice(PIECES[random.below(PIECES.len())].as_bytes());
        }
        for file in files {
            std::fs::write(dir.join(file), &data).unwrap();
        }
        let _ = NameStore::load(&dir);
        let _ = TriggerRumble::load(&dir);
        let _ = Chatpads::load(&dir);
        let _ = WakeSetting::load(&dir);
        let _ = IdleSetting::load(&dir);
        if let Ok(store) = TuningStore::load(&dir) {
            profiles += u32::from(store.get(ID) != TuningStore::in_memory().get(ID));
        }
    });
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(profiles > 40, "{profiles}");
}
