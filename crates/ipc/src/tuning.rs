// SPDX-License-Identifier: GPL-2.0-or-later
//! Per-controller settings, kept per stable controller ID in
//! `controller-tuning` in the service's state directory: named profiles
//! (tuning and button map), which one is active, and the chosen Guide
//! light.
//!
//! ```text
//! ruxone controller tuning v2
//! <32 hex digits>\t[active=<n>] [guide-mode=<m> guide-brightness=<b>] [profile-button=<button>]\tname=Default <pairs>\tname=<name> <pairs> ...
//! ```
//!
//! A profile's pairs are tuning keys ([`KEYS`]) and button map entries
//! `map-<button>=<button or off>`; only values that differ from the
//! defaults are written. Names are `%`-escaped. A line that does not
//! parse as a whole is dropped on load. A version 1 file (one profile per
//! line, no names) is read and written back as version 2. The radio loop
//! reads the settings while it runs; clients change them over D-Bus.

use std::io;
use std::path::Path;

use ruxone_controller::ButtonMap;
use ruxone_controller::remap::{BUTTONS, OFF, button};
use ruxone_controller::tuning::{Curve, GuideLight, Profile, StickTuning, TriggerTuning, Tuning};

use crate::kept::{Entries, Format, Kept, MAX_CONTROLLERS};
use crate::names::known_lines;
use crate::{is_id, validate_name};

pub const TUNING_FILE: &str = "controller-tuning";
const HEADER: &str = "ruxone controller tuning v2";
const HEADER_V1: &str = "ruxone controller tuning v1";

/// One setting's value, typed as on D-Bus: a percentage (`y`), a curve
/// name (`s`) or a switch (`b`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Value {
    Percent(u8),
    Curve(Curve),
    Switch(bool),
}

impl Value {
    fn text(&self) -> String {
        match self {
            Self::Percent(n) => n.to_string(),
            Self::Curve(c) => c.as_str().to_owned(),
            Self::Switch(on) => if *on { "on" } else { "off" }.to_owned(),
        }
    }
}

/// What kind of value a key takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Percent,
    Curve,
    Switch,
}

/// The tuning keys, in the order apps show them.
pub const KEYS: [(&str, Kind); 16] = [
    ("left-inner", Kind::Percent),
    ("left-outer", Kind::Percent),
    ("left-curve", Kind::Curve),
    ("left-curve-strength", Kind::Percent),
    ("left-invert-y", Kind::Switch),
    ("right-inner", Kind::Percent),
    ("right-outer", Kind::Percent),
    ("right-curve", Kind::Curve),
    ("right-curve-strength", Kind::Percent),
    ("right-invert-y", Kind::Switch),
    ("left-trigger-start", Kind::Percent),
    ("left-trigger-end", Kind::Percent),
    ("right-trigger-start", Kind::Percent),
    ("right-trigger-end", Kind::Percent),
    (SWAP_STICKS, Kind::Switch),
    ("rumble", Kind::Percent),
];
/// Each stick moves the axes of the other one.
const SWAP_STICKS: &str = "swap-sticks";
/// The Guide light, read-only in `Tuning` (set with `SetGuideLed`).
pub const GUIDE_MODE: &str = "guide-mode";
pub const GUIDE_BRIGHTNESS: &str = "guide-brightness";

pub fn kind(key: &str) -> Option<Kind> {
    KEYS.iter().find(|(k, _)| *k == key).map(|(_, kind)| *kind)
}

fn stick(tuning: &Tuning, left: bool) -> &StickTuning {
    if left { &tuning.left } else { &tuning.right }
}

fn stick_mut(tuning: &mut Tuning, left: bool) -> &mut StickTuning {
    if left {
        &mut tuning.left
    } else {
        &mut tuning.right
    }
}

fn trigger_mut(tuning: &mut Tuning, left: bool) -> &mut TriggerTuning {
    if left {
        &mut tuning.left_trigger
    } else {
        &mut tuning.right_trigger
    }
}

/// The value of tuning key `key`.
pub fn get(tuning: &Tuning, key: &str) -> Option<Value> {
    if key == "rumble" {
        return Some(Value::Percent(tuning.rumble));
    }
    if key == SWAP_STICKS {
        return Some(Value::Switch(tuning.swap_sticks));
    }
    let (left, rest) = match key.split_once('-')? {
        ("left", rest) => (true, rest),
        ("right", rest) => (false, rest),
        _ => return None,
    };
    let trigger = if left {
        tuning.left_trigger
    } else {
        tuning.right_trigger
    };
    let s = stick(tuning, left);
    Some(match rest {
        "inner" => Value::Percent(s.inner),
        "outer" => Value::Percent(s.outer),
        "curve" => Value::Curve(s.curve),
        "curve-strength" => Value::Percent(s.curve_strength),
        "invert-y" => Value::Switch(s.invert_y),
        "trigger-start" => Value::Percent(trigger.low),
        "trigger-end" => Value::Percent(trigger.high),
        _ => return None,
    })
}

/// Set tuning key `key`; an unknown key or a value of the wrong kind is an
/// error. Limits are checked by [`Tuning::validate`] afterwards.
pub fn set(tuning: &mut Tuning, key: &str, value: Value) -> Result<(), String> {
    let wrong = || format!("{key}: wrong kind of value");
    if key == "rumble" {
        let Value::Percent(n) = value else {
            return Err(wrong());
        };
        tuning.rumble = n;
        return Ok(());
    }
    if key == SWAP_STICKS {
        let Value::Switch(on) = value else {
            return Err(wrong());
        };
        tuning.swap_sticks = on;
        return Ok(());
    }
    let (left, rest) = match key.split_once('-') {
        Some(("left", rest)) => (true, rest),
        Some(("right", rest)) => (false, rest),
        _ => return Err(format!("unknown setting {key}")),
    };
    match (rest, value) {
        ("inner", Value::Percent(n)) => stick_mut(tuning, left).inner = n,
        ("outer", Value::Percent(n)) => stick_mut(tuning, left).outer = n,
        ("curve", Value::Curve(c)) => stick_mut(tuning, left).curve = c,
        ("curve-strength", Value::Percent(n)) => stick_mut(tuning, left).curve_strength = n,
        ("invert-y", Value::Switch(on)) => stick_mut(tuning, left).invert_y = on,
        ("trigger-start", Value::Percent(n)) => trigger_mut(tuning, left).low = n,
        ("trigger-end", Value::Percent(n)) => trigger_mut(tuning, left).high = n,
        (
            "inner" | "outer" | "curve" | "curve-strength" | "invert-y" | "trigger-start"
            | "trigger-end",
            _,
        ) => return Err(wrong()),
        _ => return Err(format!("unknown setting {key}")),
    }
    Ok(())
}

/// A value from its stored text.
fn parse(kind: Kind, text: &str) -> Option<Value> {
    Some(match kind {
        Kind::Percent => Value::Percent(text.parse().ok()?),
        Kind::Curve => Value::Curve(Curve::parse(text)?),
        Kind::Switch => match text {
            "on" => Value::Switch(true),
            "off" => Value::Switch(false),
            _ => return None,
        },
    })
}

/// The name of the first profile of every controller, which cannot be
/// removed or renamed.
pub const DEFAULT_PROFILE: &str = "Default";
/// Profiles per controller, the default one included.
pub const MAX_PROFILES: usize = 8;
/// Prefix of a button map key in the file: `map-<button>=<button or off>`.
const MAP_PREFIX: &str = "map-";
/// The controller's key for the profile button in the file.
const PROFILE_BUTTON: &str = "profile-button";
const GUIDE: &str = "guide";

/// One named set of tuning and button map.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedProfile {
    pub name: String,
    pub tuning: Tuning,
    pub map: ButtonMap,
}

impl NamedProfile {
    /// A profile that leaves input unchanged.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            tuning: Tuning::DEFAULT,
            map: ButtonMap::IDENTITY,
        }
    }
}

/// Everything kept for one controller: its profiles, which one is active,
/// and the Guide light if one was chosen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    /// The first is [`DEFAULT_PROFILE`].
    pub profiles: Vec<NamedProfile>,
    pub active: usize,
    pub guide: Option<GuideLight>,
    /// The button that selects the next profile while Guide is held, an
    /// index of [`BUTTONS`].
    pub profile_button: Option<usize>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            profiles: vec![NamedProfile::new(DEFAULT_PROFILE)],
            active: 0,
            guide: None,
            profile_button: None,
        }
    }
}

/// A profile name: as a controller name, and not empty.
fn check_profile_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("profile name is empty".into());
    }
    validate_name(name).map_err(|e| format!("profile {e}"))
}

impl Settings {
    /// What applies to the controller: the active profile and the light.
    pub fn applied(&self) -> Profile {
        let active = &self.profiles[self.active.min(self.profiles.len() - 1)];
        Profile {
            tuning: active.tuning,
            map: active.map,
            // With one profile there is nothing to change to, so Guide is
            // not held back either.
            profile_button: self.profile_button.filter(|_| self.profiles.len() > 1),
            guide: self.guide,
        }
    }

    pub fn active_name(&self) -> &str {
        self.profiles
            .get(self.active)
            .map_or(DEFAULT_PROFILE, |p| p.name.as_str())
    }

    pub fn names(&self) -> Vec<String> {
        self.profiles.iter().map(|p| p.name.clone()).collect()
    }

    fn find(&self, name: &str) -> Result<usize, String> {
        self.profiles
            .iter()
            .position(|p| p.name == name)
            .ok_or_else(|| format!("no profile {name}"))
    }

    /// Write `profile`'s tuning and map into the active profile and its
    /// light into the settings. The profile button stays.
    pub fn set_applied(&mut self, profile: Profile) {
        if let Some(active) = self.profiles.get_mut(self.active) {
            active.tuning = profile.tuning;
            active.map = profile.map;
        }
        self.guide = profile.guide;
    }

    /// Add a profile that leaves input unchanged; the active one stays.
    pub fn add(&mut self, name: &str) -> Result<(), String> {
        check_profile_name(name)?;
        if self.find(name).is_ok() {
            return Err(format!("profile {name} exists"));
        }
        if self.profiles.len() >= MAX_PROFILES {
            return Err(format!("at most {MAX_PROFILES} profiles"));
        }
        self.profiles.push(NamedProfile::new(name));
        Ok(())
    }

    /// Remove a profile other than the default one; when it was active,
    /// the default one becomes active.
    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        let index = self.find(name)?;
        if index == 0 {
            return Err("the default profile cannot be removed".into());
        }
        self.profiles.remove(index);
        if self.active == index {
            self.active = 0;
        } else if self.active > index {
            self.active -= 1;
        }
        Ok(())
    }

    pub fn rename(&mut self, name: &str, new_name: &str) -> Result<(), String> {
        let index = self.find(name)?;
        if index == 0 {
            return Err("the default profile cannot be renamed".into());
        }
        check_profile_name(new_name)?;
        if name != new_name && self.find(new_name).is_ok() {
            return Err(format!("profile {new_name} exists"));
        }
        self.profiles[index].name = new_name.to_owned();
        Ok(())
    }

    pub fn select(&mut self, name: &str) -> Result<(), String> {
        self.active = self.find(name)?;
        Ok(())
    }

    /// Whether any profile, active or not, changes input or rumble, or a
    /// button changes the profile. The Guide light does neither.
    pub fn shapes_input(&self) -> bool {
        (self.profile_button.is_some() && self.profiles.len() > 1)
            || self
                .profiles
                .iter()
                .any(|p| !p.tuning.is_default() || !p.map.is_identity())
    }

    /// Make the next profile active, after the last one the first.
    pub fn select_next(&mut self) -> Result<(), String> {
        if self.profiles.len() < 2 {
            return Err("there is only one profile".into());
        }
        self.active = (self.active + 1) % self.profiles.len();
        Ok(())
    }

    /// The name of the profile button, or [`OFF`].
    pub fn profile_button_name(&self) -> &'static str {
        self.profile_button
            .and_then(|index| BUTTONS.get(index))
            .map_or(OFF, |(name, _)| name)
    }

    /// Set the profile button from its name or [`OFF`].
    pub fn set_profile_button(&mut self, name: &str) -> Result<(), String> {
        self.profile_button = match name {
            OFF => None,
            GUIDE => return Err("guide is held with the profile button".into()),
            _ => Some(button(name).ok_or_else(|| format!("unknown button {name}"))?),
        };
        Ok(())
    }

    /// Whether everything is in range: names, tuning, light, active.
    fn check(&self) -> Result<(), String> {
        match self.profiles.first() {
            Some(first) if first.name == DEFAULT_PROFILE => {}
            _ => return Err("the default profile is missing".into()),
        }
        if self.profiles.len() > MAX_PROFILES || self.active >= self.profiles.len() {
            return Err("profiles out of range".into());
        }
        for (i, p) in self.profiles.iter().enumerate() {
            if i > 0 {
                check_profile_name(&p.name)?;
            }
            if self.profiles[..i].iter().any(|q| q.name == p.name) {
                return Err(format!("profile {} twice", p.name));
            }
            p.tuning.validate().map_err(|e| e.to_string())?;
        }
        if self.guide.is_some_and(|g| !g.valid()) {
            return Err("invalid Guide light".into());
        }
        Ok(())
    }
}

/// `%`-escape what would break a line: `%`, space, tab, `=`, line ends.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '%' | ' ' | '\t' | '=' | '\n' | '\r' => out.push_str(&format!("%{:02X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn unescape(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A version 1 line's settings (tuning and light of the one profile);
/// `None` if any part does not parse or is out of range.
fn parse_line_v1(text: &str) -> Option<Settings> {
    let mut settings = Settings::default();
    let (mut mode, mut brightness) = (None, None);
    for pair in text.split(' ').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=')?;
        match key {
            GUIDE_MODE => mode = Some(value.parse().ok()?),
            GUIDE_BRIGHTNESS => brightness = Some(value.parse().ok()?),
            _ => set(
                &mut settings.profiles[0].tuning,
                key,
                parse(kind(key)?, value)?,
            )
            .ok()?,
        }
    }
    settings.guide = guide(mode, brightness)?;
    settings.check().ok()?;
    Some(settings)
}

/// The light from its two stored halves: `Some(None)` without either.
fn guide(mode: Option<u8>, brightness: Option<u8>) -> Option<Option<GuideLight>> {
    match (mode, brightness) {
        (Some(mode), Some(brightness)) => {
            let guide = GuideLight { mode, brightness };
            guide.valid().then_some(Some(guide))
        }
        (None, None) => Some(None),
        _ => None,
    }
}

/// One profile from its stored field: `name=…` then tuning and map pairs.
fn parse_profile(text: &str) -> Option<NamedProfile> {
    let mut pairs = text.split(' ').filter(|p| !p.is_empty());
    let name = unescape(pairs.next()?.strip_prefix("name=")?)?;
    let mut profile = NamedProfile::new(&name);
    for pair in pairs {
        let (key, value) = pair.split_once('=')?;
        if let Some(button) = key.strip_prefix(MAP_PREFIX) {
            profile.map.set_by_name(button, value).then_some(())?;
        } else {
            set(&mut profile.tuning, key, parse(kind(key)?, value)?).ok()?;
        }
    }
    Some(profile)
}

/// A version 2 line's settings: controller pairs, then a field per
/// profile; `None` if any part does not parse or is out of range.
fn parse_line(text: &str) -> Option<Settings> {
    let mut fields = text.split('\t');
    let (mut active, mut mode, mut brightness) = (0, None, None);
    let mut rest = Settings::default();
    for pair in fields.next()?.split(' ').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=')?;
        match key {
            "active" => active = value.parse().ok()?,
            GUIDE_MODE => mode = Some(value.parse().ok()?),
            GUIDE_BRIGHTNESS => brightness = Some(value.parse().ok()?),
            PROFILE_BUTTON => rest.set_profile_button(value).ok()?,
            _ => return None,
        }
    }
    let settings = Settings {
        profiles: fields.map(parse_profile).collect::<Option<_>>()?,
        active,
        guide: guide(mode, brightness)?,
        ..rest
    };
    settings.check().ok()?;
    Some(settings)
}

fn tuning_pairs(tuning: &Tuning) -> impl Iterator<Item = String> + '_ {
    let defaults = Tuning::DEFAULT;
    KEYS.iter().filter_map(move |(key, _)| {
        let value = get(tuning, key)?;
        (Some(&value) != get(&defaults, key).as_ref()).then(|| format!("{key}={}", value.text()))
    })
}

fn line(settings: &Settings) -> String {
    let mut head = Vec::new();
    if settings.active != 0 {
        head.push(format!("active={}", settings.active));
    }
    if let Some(guide) = settings.guide {
        head.push(format!("{GUIDE_MODE}={}", guide.mode));
        head.push(format!("{GUIDE_BRIGHTNESS}={}", guide.brightness));
    }
    if settings.profile_button.is_some() {
        head.push(format!(
            "{PROFILE_BUTTON}={}",
            settings.profile_button_name()
        ));
    }
    let mut fields = vec![head.join(" ")];
    for p in &settings.profiles {
        let mut parts = vec![format!("name={}", escape(&p.name))];
        parts.extend(tuning_pairs(&p.tuning));
        for (index, (button, _)) in BUTTONS.iter().enumerate() {
            if p.map.target(index) != Some(index) {
                parts.push(format!("{MAP_PREFIX}{button}={}", p.map.target_name(index)));
            }
        }
        fields.push(parts.join(" "));
    }
    fields.join("\t")
}

/// Cheap to clone; every clone sees the same settings.
#[derive(Clone, Debug, Default)]
pub struct TuningStore(Kept<Settings>);

impl TuningStore {
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Load `dir/controller-tuning`; a missing file is empty, and lines
    /// that do not parse are dropped. A version 1 file is read and
    /// written back as version 2 on the next change.
    pub fn load(dir: &Path) -> io::Result<Self> {
        let format = Format {
            header: HEADER,
            parse: parse_file,
            line,
        };
        Kept::load(dir.join(TUNING_FILE), format).map(Self)
    }

    /// Read the file again, as another service may have changed it. Returns
    /// the IDs with other settings now; nothing changes on an error.
    pub fn refresh(&self) -> io::Result<Vec<String>> {
        self.0.refresh()
    }

    /// The settings of `id`: one default profile if none were chosen.
    pub fn settings(&self, id: &str) -> Settings {
        self.0.get(id, |s| s.cloned().unwrap_or_default())
    }

    /// What applies to `id` now: its active profile and light.
    pub fn get(&self, id: &str) -> Profile {
        self.0
            .get(id, |s| s.map_or_else(Profile::default, Settings::applied))
    }

    /// Change the active profile and light of `id` with `change` and store
    /// them; unchanged on an error (a refused value or a failed write).
    pub fn update(
        &self,
        id: &str,
        change: impl FnOnce(&mut Profile) -> Result<(), String>,
    ) -> Result<Profile, String> {
        let settings = self.update_settings(id, |s| {
            let mut profile = s.applied();
            change(&mut profile)?;
            s.set_applied(profile);
            Ok(())
        })?;
        Ok(settings.applied())
    }

    /// Change every setting of `id` (profiles, active, light) with
    /// `change` and store them; unchanged on an error.
    pub fn update_settings(
        &self,
        id: &str,
        change: impl FnOnce(&mut Settings) -> Result<(), String>,
    ) -> Result<Settings, String> {
        let mut settings = Settings::default();
        self.0.change(id, |old| {
            settings = old.cloned().unwrap_or_default();
            change(&mut settings)?;
            settings.check()?;
            Ok((settings != Settings::default()).then(|| settings.clone()))
        })?;
        Ok(settings)
    }
}

/// The settings in a file; version 1 has another first line than `header`.
fn parse_file(text: &str, header: &str) -> io::Result<Entries<Settings>> {
    let (header, parse): (_, fn(&str) -> Option<Settings>) =
        if text.lines().next() == Some(HEADER_V1) {
            (HEADER_V1, parse_line_v1)
        } else {
            (header, parse_line)
        };
    let mut settings = Entries::new();
    for line in known_lines(text, header)? {
        if let Some((id, rest)) = line.split_once('\t')
            && is_id(id)
            && settings.len() < MAX_CONTROLLERS
            && let Some(s) = parse(rest)
        {
            settings.insert(id.to_owned(), s);
        }
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn keys_round_trip() {
        let mut t = Tuning::DEFAULT;
        for (key, kind) in KEYS {
            let value = get(&t, key).unwrap_or_else(|| panic!("{key}"));
            let expected = match kind {
                Kind::Percent => matches!(value, Value::Percent(_)),
                Kind::Curve => matches!(value, Value::Curve(_)),
                Kind::Switch => matches!(value, Value::Switch(_)),
            };
            assert!(expected, "{key}");
            assert_eq!(set(&mut t, key, value), Ok(()));
        }
        assert_eq!(t, Tuning::DEFAULT);
        assert!(set(&mut t, "left-inner", Value::Switch(true)).is_err());
        assert!(set(&mut t, "rumble", Value::Curve(Curve::Smooth)).is_err());
        assert!(set(&mut t, "swap-sticks", Value::Percent(1)).is_err());
        assert!(set(&mut t, "middle-inner", Value::Percent(1)).is_err());
        assert!(set(&mut t, "left-sideways", Value::Percent(1)).is_err());
        assert!(get(&t, GUIDE_MODE).is_none());
        set(&mut t, "right-curve", Value::Curve(Curve::Aggressive))
            .unwrap_or_else(|e| panic!("{e}"));
        set(&mut t, "left-trigger-end", Value::Percent(80)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.right.curve, Curve::Aggressive);
        assert_eq!(t.left_trigger.high, 80);
        assert_eq!(t.right_trigger.high, 100);
    }

    #[test]
    fn lines() {
        assert_eq!(line(&Settings::default()), "\tname=Default");
        let mut s = Settings::default();
        s.profiles[0].tuning.left.inner = 8;
        s.profiles[0].tuning.right.invert_y = true;
        s.profiles[0].tuning.rumble = 40;
        s.guide = Some(GuideLight {
            mode: 1,
            brightness: 9,
        });
        s.add("Race 50% = fast").unwrap_or_else(|e| panic!("{e}"));
        s.profiles[1].map.set_by_name("a", "b");
        s.profiles[1].map.set_by_name("p1", "off");
        s.profiles[1].tuning.swap_sticks = true;
        s.select("Race 50% = fast")
            .unwrap_or_else(|e| panic!("{e}"));
        let text = line(&s);
        assert_eq!(
            text,
            "active=1 guide-mode=1 guide-brightness=9\t\
             name=Default left-inner=8 right-invert-y=on rumble=40\t\
             name=Race%2050%25%20%3D%20fast swap-sticks=on map-a=b map-p1=off"
        );
        assert_eq!(parse_line(&text), Some(s.clone()));
        let applied = s.applied();
        assert!(applied.tuning.swap_sticks, "of the active profile alone");
        assert!(!s.profiles[0].tuning.swap_sticks);
        assert_eq!(applied.map.target_name(0), "b");
        assert_eq!(applied.guide, s.guide);
        // A curve stored before it had a strength is the full curve.
        let old = parse_line("\tname=Default left-curve=smooth").unwrap_or_default();
        assert_eq!(old.profiles[0].tuning.left.curve, Curve::Smooth);
        assert_eq!(old.profiles[0].tuning.left.curve_strength, 100);
        assert_eq!(line(&old), "\tname=Default left-curve=smooth");
        let mut weaker = old;
        weaker.profiles[0].tuning.left.curve_strength = 40;
        let text = line(&weaker);
        assert_eq!(
            text,
            "\tname=Default left-curve=smooth left-curve-strength=40"
        );
        assert_eq!(parse_line(&text), Some(weaker));
        assert_eq!(parse_line("\tname=Default left-curve-strength=101"), None);
        // Any bad part drops the whole line.
        assert_eq!(
            parse_line("\tname=Default left-inner=80"),
            None,
            "out of range"
        );
        assert_eq!(parse_line("\tname=Default left-inner=x"), None);
        assert_eq!(parse_line("\tname=Default map-a=z"), None);
        assert_eq!(parse_line("\tname=Other"), None, "no default profile");
        assert_eq!(
            parse_line("active=1\tname=Default"),
            None,
            "no such profile"
        );
        assert_eq!(parse_line("\tname=Default\tname=Default"), None, "twice");
        assert_eq!(parse_line("nope=1\tname=Default"), None);
        assert_eq!(
            parse_line("guide-mode=1\tname=Default"),
            None,
            "half a light"
        );
        assert_eq!(parse_line("\tname=Bad%2"), None);
        assert_eq!(parse_line(""), None);
        // Version 1.
        let mut v1 = Settings::default();
        v1.profiles[0].tuning.left.inner = 8;
        assert_eq!(parse_line_v1("left-inner=8"), Some(v1));
        assert_eq!(parse_line_v1("left-inner=80"), None);
        assert_eq!(parse_line_v1("guide-mode=9 guide-brightness=1"), None);
        assert_eq!(parse_line_v1(""), Some(Settings::default()));
    }

    #[test]
    fn profile_button() {
        let mut s = Settings::default();
        assert_eq!(s.profile_button_name(), OFF);
        assert!(s.set_profile_button("guide").is_err());
        assert!(s.set_profile_button("start").is_err());
        assert_eq!(s, Settings::default());
        s.set_profile_button("view")
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(line(&s), "profile-button=view\tname=Default");
        assert_eq!(parse_line(&line(&s)), Some(s.clone()));
        assert_eq!(parse_line("profile-button=guide\tname=Default"), None);
        // Nothing to change to yet, so games get Guide at once.
        assert_eq!(s.applied().profile_button, None);
        assert!(s.select_next().is_err());
        s.add("Two").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(s.applied().profile_button, button("view"));
        for name in ["Two", DEFAULT_PROFILE] {
            s.select_next().unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(s.active_name(), name);
        }
        s.set_applied(Profile::default());
        assert_eq!(s.profile_button_name(), "view", "not part of a profile");
        s.set_profile_button(OFF).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(line(&s), "\tname=Default\tname=Two");
    }

    #[test]
    fn profiles_add_remove_rename_select() {
        let mut s = Settings::default();
        assert_eq!(s.active_name(), DEFAULT_PROFILE);
        assert!(s.add("").is_err());
        assert!(s.add(" x").is_err());
        assert!(s.add(DEFAULT_PROFILE).is_err());
        for n in 1..MAX_PROFILES {
            s.add(&format!("p{n}")).unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(s.add("one too many").is_err());
        s.select("p3").unwrap_or_else(|e| panic!("{e}"));
        assert!(s.select("nope").is_err());
        // Removing one before the active keeps the active one.
        s.remove("p1").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(s.active_name(), "p3");
        assert!(s.remove(DEFAULT_PROFILE).is_err());
        assert!(s.rename(DEFAULT_PROFILE, "x").is_err());
        assert!(s.rename("p3", "p2").is_err(), "taken");
        s.rename("p3", "Racing").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(s.active_name(), "Racing");
        // Removing the active one makes the default active.
        s.remove("Racing").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(s.active_name(), DEFAULT_PROFILE);
        assert!(s.check().is_ok());
    }

    #[test]
    fn kept_per_controller() {
        let dir = std::env::temp_dir().join(format!("ruxone-ipc-tuning-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let load = || TuningStore::load(&dir).unwrap_or_else(|e| panic!("{e}"));
        let (a, b) = ("0a".repeat(16), "0b".repeat(16));
        let store = load();
        assert_eq!(store.get(&a), Profile::default());
        let p = store
            .clone()
            .update(&a, |p| {
                p.tuning.left.outer = 90;
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(p.tuning.left.outer, 90);
        assert_eq!(store.get(&a), p, "clones share the settings");
        assert_eq!(load().get(&a), p, "kept across a restart");
        assert_eq!(load().get(&b), Profile::default());
        // Refused values change nothing.
        let refused = store.update(&a, |p| {
            p.tuning.left.inner = 95;
            Ok(())
        });
        assert!(refused.is_err());
        assert_eq!(load().get(&a), p);
        assert!(store.update("nope", |_| Ok(())).is_err());
        // Back to the defaults: the line goes.
        store
            .update(&a, |p| {
                *p = Profile::default();
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{e}"));
        let text = fs::read_to_string(dir.join(TUNING_FILE)).unwrap_or_default();
        assert_eq!(text, format!("{HEADER}\n"));
        // Lines that do not parse are dropped, the others kept.
        let text = format!(
            "{HEADER}\n{a}\t\tname=Default left-inner=99\n{b}\t\tname=Default rumble=10\nshort\t\tname=Default rumble=1\n"
        );
        fs::write(dir.join(TUNING_FILE), text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(load().get(&a), Profile::default());
        assert_eq!(load().get(&b).tuning.rumble, 10);
        // A version 1 file is read, and written back as version 2.
        let text = format!("{HEADER_V1}\n{a}\tleft-inner=9 guide-mode=1 guide-brightness=5\n");
        fs::write(dir.join(TUNING_FILE), text).unwrap_or_else(|e| panic!("{e}"));
        let store = load();
        assert_eq!(store.get(&a).tuning.left.inner, 9);
        store
            .update_settings(&a, |s| s.add("Two"))
            .unwrap_or_else(|e| panic!("{e}"));
        let text = fs::read_to_string(dir.join(TUNING_FILE)).unwrap_or_default();
        assert_eq!(
            text,
            format!(
                "{HEADER}\n{a}\tguide-mode=1 guide-brightness=5\tname=Default left-inner=9\tname=Two\n"
            )
        );
        // The active profile is what applies, and what `update` changes.
        store
            .update_settings(&a, |s| s.select("Two"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(load().get(&a).tuning, Tuning::DEFAULT);
        assert_eq!(load().get(&a).guide.map(|g| g.brightness), Some(5));
        store
            .update(&a, |p| {
                p.map.set_by_name("a", "off");
                Ok(())
            })
            .unwrap_or_else(|e| panic!("{e}"));
        let s = load().settings(&a);
        assert_eq!(s.profiles[1].map.target(0), None);
        assert!(s.profiles[0].map.is_identity());
        // A newer version's file is refused, not overwritten.
        fs::write(dir.join(TUNING_FILE), "ruxone controller tuning v3\n")
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(TuningStore::load(&dir).is_err());
        let text = format!("{HEADER}\n{b}\t\tname=Default rumble=10\n");
        fs::write(dir.join(TUNING_FILE), text).unwrap_or_else(|e| panic!("{e}"));
        // Not writable: an error, and the old value stays.
        let store = load();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            store
                .update(&b, |p| {
                    p.tuning.rumble = 20;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(store.get(&b).tuning.rumble, 10);
    }
}
