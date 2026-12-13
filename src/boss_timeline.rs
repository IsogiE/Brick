//! The review timeline's boss row and officer notes.
//!
//! Boss events come only from the pull's own Warcraft Logs log (served by Brick
//! Server); nothing here predicts or infers what a boss does. Each member picks
//! which of a boss's logged abilities the row shows, remembered on this device.
//! Notes are the officers' short reminders at fight times, one list per boss and
//! difficulty, kept on Brick Server and shared with the whole roster.
use crate::warcraftlogs::{EventKind, RaidEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

const PICKS_FILE: &str = "boss-timeline-v1.json";
const MAX_PICKS_BYTES: u64 = 256 * 1024;
const MAX_BOSSES: usize = 200;
const MAX_ABILITIES: usize = 400;
pub const MAX_NOTES: usize = 50;
pub const MAX_NOTE_TEXT: usize = 120;
const MAX_NOTE_MS: i64 = 24 * 60 * 60 * 1000;

/// Which logged abilities each boss's row shows, by ability name (one ability is
/// often logged under several spell IDs). Without a choice, the abilities cast by
/// an enemy Warcraft Logs lists as a boss are shown and adds' are not.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BossPicks {
    /// encounter -> ability name -> shown
    #[serde(default)]
    choices: BTreeMap<u64, BTreeMap<String, bool>>,
    /// The member turned the timeline's boss row off.
    #[serde(default)]
    pub hide_row: bool,
}

impl BossPicks {
    pub fn load() -> Self {
        Self::read().unwrap_or_default()
    }

    fn path() -> Result<PathBuf, String> {
        Ok(crate::addon::config_dir()?.join(PICKS_FILE))
    }

    fn read() -> Option<Self> {
        let path = Self::path().ok()?;
        if std::fs::metadata(&path).ok()?.len() > MAX_PICKS_BYTES {
            return None;
        }
        let picks: Self = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        picks.valid().then_some(picks)
    }

    fn valid(&self) -> bool {
        self.choices.len() <= MAX_BOSSES
            && self
                .choices
                .values()
                .all(|abilities| abilities.len() <= MAX_ABILITIES)
    }

    pub fn save(&self) -> Result<(), String> {
        if !self.valid() {
            return Err("Too many boss ability choices to save.".into());
        }
        let bytes = serde_json::to_vec(self).map_err(|_| "Couldn't save boss abilities.")?;
        crate::atomic_file::write(&Self::path()?, &bytes)
            .map_err(|_| "Couldn't save boss abilities.".into())
    }

    /// The boss's own abilities by default; an add's only when picked.
    pub fn shown(&self, encounter: u64, event: &RaidEvent) -> bool {
        if event.kind != EventKind::Boss || event.phase.is_some() {
            return false;
        }
        self.choices
            .get(&encounter)
            .and_then(|abilities| abilities.get(&event.ability))
            .copied()
            .unwrap_or(event.class == "Boss")
    }

    pub fn set(&mut self, encounter: u64, event: &RaidEvent, shown: bool) {
        let default = event.class == "Boss";
        let abilities = self.choices.entry(encounter).or_default();
        if shown == default {
            abilities.remove(&event.ability);
        } else if abilities.len() < MAX_ABILITIES {
            abilities.insert(event.ability.clone(), shown);
        }
        if abilities.is_empty() {
            self.choices.remove(&encounter);
        }
        while self.choices.len() > MAX_BOSSES {
            let Some(first) = self.choices.keys().next().copied() else {
                break;
            };
            if first == encounter {
                break;
            }
            self.choices.remove(&first);
        }
    }
}

/// One logged ability of the pull, for the picker: who cast it and how often.
#[derive(Clone, Debug)]
pub struct LoggedAbility {
    pub sample: RaidEvent,
    pub count: usize,
}

/// The pull's logged boss abilities, one entry per name, boss casters first.
pub fn logged_abilities(events: &[RaidEvent]) -> Vec<LoggedAbility> {
    let mut by_name: BTreeMap<&str, LoggedAbility> = BTreeMap::new();
    for event in events
        .iter()
        .filter(|event| event.kind == EventKind::Boss && event.phase.is_none())
    {
        by_name
            .entry(event.ability.as_str())
            .and_modify(|entry| {
                entry.count += 1;
                // An ability cast by a boss and an add counts as the boss's.
                if event.class == "Boss" && entry.sample.class != "Boss" {
                    entry.sample = event.clone();
                }
            })
            .or_insert_with(|| LoggedAbility {
                sample: event.clone(),
                count: 1,
            });
    }
    let mut list: Vec<_> = by_name.into_values().collect();
    list.sort_by(|a, b| {
        (b.sample.class == "Boss")
            .cmp(&(a.sample.class == "Boss"))
            .then_with(|| a.sample.ability.cmp(&b.sample.ability))
    });
    list
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BossNote {
    /// Milliseconds from the pull's start.
    pub at_ms: i64,
    pub text: String,
}

/// One boss and difficulty's shared notes, with the server's revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BossNotes {
    pub encounter: u64,
    pub difficulty: u64,
    pub revision: u64,
    pub notes: Vec<BossNote>,
    pub can_edit: bool,
    /// Competitor notes only: officers' video nudge per pull id, in ms.
    pub syncs: BTreeMap<u64, i64>,
    /// Competitor notes only: the nudge per pull and stream recording
    /// ("youtube/<id>"), since each stream has its own delay.
    pub stream_syncs: BTreeMap<u64, BTreeMap<String, i64>>,
}

/// The largest video nudge the server keeps, either way.
pub const MAX_SYNC_MS: i64 = 10 * 60 * 1000;

impl BossNotes {
    pub fn parse(body: &Value) -> Option<Self> {
        let notes = body["notes"]
            .as_array()
            .filter(|notes| notes.len() <= MAX_NOTES)?;
        let mut notes: Vec<BossNote> = notes
            .iter()
            .map(|note| {
                let at_ms = note["atMs"]
                    .as_i64()
                    .filter(|at| (0..=MAX_NOTE_MS).contains(at))?;
                let text: String = note["text"]
                    .as_str()?
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_NOTE_TEXT)
                    .collect();
                (!text.trim().is_empty()).then_some(BossNote { at_ms, text })
            })
            .collect::<Option<_>>()?;
        notes.sort_by(|a, b| a.at_ms.cmp(&b.at_ms).then_with(|| a.text.cmp(&b.text)));
        let syncs = match body.get("syncs") {
            None => BTreeMap::new(),
            Some(syncs) => syncs
                .as_object()?
                .iter()
                .map(|(pull, offset)| {
                    let offset = offset
                        .as_i64()
                        .filter(|offset| offset.abs() <= MAX_SYNC_MS && *offset != 0)?;
                    Some((pull.parse().ok()?, offset))
                })
                .collect::<Option<_>>()?,
        };
        let stream_syncs = match body.get("streamSyncs") {
            None => BTreeMap::new(),
            Some(syncs) => syncs
                .as_object()?
                .iter()
                .map(|(pull, videos)| {
                    let videos = videos
                        .as_object()?
                        .iter()
                        .map(|(video, offset)| {
                            let offset = offset
                                .as_i64()
                                .filter(|offset| offset.abs() <= MAX_SYNC_MS && *offset != 0)?;
                            Some((video.clone(), offset))
                        })
                        .collect::<Option<BTreeMap<_, _>>>()?;
                    Some((pull.parse().ok()?, videos))
                })
                .collect::<Option<_>>()?,
        };
        Some(Self {
            encounter: body["encounter"].as_u64()?,
            difficulty: body["difficulty"].as_u64()?,
            revision: body["revision"].as_u64()?,
            notes,
            can_edit: body["canEdit"].as_bool().unwrap_or(false),
            syncs,
            stream_syncs,
        })
    }

    /// A copy with one note added, checked like the server checks it.
    pub fn with_note(&self, at_ms: i64, text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty()
            || text.chars().count() > MAX_NOTE_TEXT
            || text.chars().any(char::is_control)
        {
            return Err(format!("A note is 1 to {MAX_NOTE_TEXT} characters."));
        }
        if !(0..=MAX_NOTE_MS).contains(&at_ms) {
            return Err("Enter a time like 1:20.".into());
        }
        if self.notes.len() >= MAX_NOTES {
            return Err(format!("A boss can have up to {MAX_NOTES} notes."));
        }
        let mut next = self.clone();
        next.notes.push(BossNote {
            at_ms,
            text: text.to_owned(),
        });
        next.notes
            .sort_by(|a, b| a.at_ms.cmp(&b.at_ms).then_with(|| a.text.cmp(&b.text)));
        Ok(next)
    }

    pub fn without(&self, index: usize) -> Self {
        let mut next = self.clone();
        if index < next.notes.len() {
            next.notes.remove(index);
        }
        next
    }
}

/// Reads a fight time typed as `m:ss`, `mm:ss` or plain seconds.
pub fn parse_clock(value: &str) -> Option<i64> {
    let value = value.trim();
    let seconds = match value.split_once(':') {
        Some((minutes, seconds)) => {
            if seconds.len() != 2 || !seconds.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let minutes: i64 = minutes.parse().ok().filter(|m| (0..=999).contains(m))?;
            let seconds: i64 = seconds.parse().ok().filter(|s| *s < 60)?;
            minutes * 60 + seconds
        }
        None => value.parse().ok().filter(|s| (0..=86_400).contains(s))?,
    };
    (!value.starts_with(['-', '+'])).then_some(seconds * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::warcraftlogs::PhaseMark;
    use serde_json::json;

    fn cast(ability_id: u64, class: &str) -> RaidEvent {
        RaidEvent {
            at_ms: 1000,
            actor_id: 1,
            observed_buff: false,
            actor: "Caster".into(),
            class: class.into(),
            ability: format!("Ability {ability_id}"),
            ability_id,
            target: None,
            target_actor_id: None,
            kind: EventKind::Boss,
            group: None,
            phase: None,
        }
    }

    #[test]
    fn the_boss_row_shows_the_boss_by_default_and_remembers_each_choice() {
        let mut picks = BossPicks::default();
        let boss = cast(10, "Boss");
        let add = cast(20, "NPC");
        assert!(picks.shown(3445, &boss));
        assert!(!picks.shown(3445, &add));
        picks.set(3445, &boss, false);
        picks.set(3445, &add, true);
        assert!(!picks.shown(3445, &boss) && picks.shown(3445, &add));
        // Another boss keeps its own defaults.
        assert!(picks.shown(3446, &boss) && !picks.shown(3446, &add));
        // Choosing the default again forgets the choice.
        picks.set(3445, &boss, true);
        picks.set(3445, &add, false);
        assert_eq!(picks, BossPicks::default());
        let mut phase = cast(0, "");
        phase.phase = Some(PhaseMark {
            id: 2,
            intermission: true,
        });
        assert!(!picks.shown(3445, &phase));
    }

    #[test]
    fn the_picker_lists_each_logged_ability_once_with_its_count() {
        let mut phase = cast(0, "");
        phase.phase = Some(PhaseMark {
            id: 2,
            intermission: false,
        });
        let list = logged_abilities(&[
            cast(20, "NPC"),
            cast(10, "Boss"),
            cast(20, "Boss"),
            cast(10, "Boss"),
            phase,
        ]);
        let summary: Vec<_> = list
            .iter()
            .map(|entry| {
                (
                    entry.sample.ability.as_str(),
                    entry.count,
                    entry.sample.class.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![("Ability 10", 2, "Boss"), ("Ability 20", 2, "Boss")]
        );
        // Two spell IDs logged under one name are one entry, and one choice.
        let mut second = cast(11, "Boss");
        second.ability = "Ability 10".into();
        assert_eq!(
            logged_abilities(&[cast(10, "Boss"), second.clone()]).len(),
            1
        );
        let mut picks = BossPicks::default();
        picks.set(1, &cast(10, "Boss"), false);
        assert!(!picks.shown(1, &second));
    }

    #[test]
    fn notes_are_read_checked_and_edited_like_the_server_checks_them() {
        let notes = BossNotes::parse(&json!({
            "encounter": 3445, "difficulty": 5, "revision": 3, "canEdit": true,
            "notes": [{ "atMs": 135000, "text": "Soak swap" }, { "atMs": 80000, "text": "Pain point" }]
        }))
        .unwrap();
        assert_eq!(
            notes.notes[0],
            BossNote {
                at_ms: 80_000,
                text: "Pain point".into()
            }
        );
        assert!(notes.can_edit);
        let added = notes.with_note(215_000, "  Spread  ").unwrap();
        assert_eq!(
            added.notes.last().unwrap(),
            &BossNote {
                at_ms: 215_000,
                text: "Spread".into()
            }
        );
        assert_eq!(added.revision, 3);
        assert!(notes.with_note(1, "").is_err());
        assert!(notes.with_note(1, &"x".repeat(121)).is_err());
        assert!(notes.with_note(-1, "x").is_err());
        assert_eq!(added.without(0).notes.len(), 2);
        assert!(BossNotes::parse(&json!({ "encounter": 1, "difficulty": 5, "revision": 0, "notes": [{ "atMs": -5, "text": "x" }] })).is_none());
        assert!(
            !BossNotes::parse(
                &json!({ "encounter": 1, "difficulty": 5, "revision": 0, "notes": [] })
            )
            .unwrap()
            .can_edit
        );
    }

    #[test]
    fn fight_times_are_typed_as_minutes_and_seconds() {
        assert_eq!(parse_clock("1:20"), Some(80_000));
        assert_eq!(parse_clock(" 12:05 "), Some(725_000));
        assert_eq!(parse_clock("95"), Some(95_000));
        for bad in ["1:2", "1:60", "a:10", "-5", "", "1:-1", "+3"] {
            assert_eq!(parse_clock(bad), None, "{bad}");
        }
    }
}
