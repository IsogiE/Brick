//! The viewer's sound for stream players: muted or not, and how loud. Brick
//! keeps it because the players' browser data is private and never saved, so
//! the providers' own players cannot remember it between streams.

use std::{
    fs::File,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};

use serde::{Deserialize, Serialize};

const MAX_BYTES: usize = 64;

/// A new viewer hears the stream at the provider's own volume. `volume` is a
/// percentage, and stays empty until a provider's player has reported one.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sound {
    pub muted: bool,
    pub volume: Option<u8>,
}

impl Sound {
    /// What a player page reported, or nothing if it is not a sound setting.
    pub fn heard(muted: bool, volume: Option<f64>, known: Option<u8>) -> Self {
        let volume = volume
            .filter(|volume| (0.0..=100.0).contains(volume))
            .map(|volume| volume.round() as u8)
            .or(known);
        Self { muted, volume }
    }

    fn valid(self) -> bool {
        self.volume.is_none_or(|volume| volume <= 100)
    }

    /// The arguments of the player page's `sound(muted, volume)`.
    pub fn arguments(self) -> String {
        match self.volume {
            Some(volume) => format!("{}, {volume}", self.muted),
            None => format!("{}, null", self.muted),
        }
    }
}

#[derive(Clone)]
pub struct Store(Arc<Mutex<State>>);

struct State {
    path: Option<PathBuf>,
    sound: Sound,
    writing: bool,
}

/// One setting for every player in this run of Brick. First called by a
/// player's preparation worker, so the small file is never read on the GUI
/// thread; later calls only share what that read found.
pub fn shared() -> Store {
    #[cfg(not(test))]
    {
        static SHARED: std::sync::OnceLock<Store> = std::sync::OnceLock::new();
        SHARED
            .get_or_init(|| {
                Store::load_from(
                    crate::addon::config_dir()
                        .ok()
                        .map(|dir| dir.join("stream-sound.json")),
                )
            })
            .clone()
    }
    // Tests never read or write the real profile.
    #[cfg(test)]
    Store::in_memory()
}

impl Store {
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self::load_from(None)
    }

    fn load_from(path: Option<PathBuf>) -> Self {
        let sound = path
            .as_ref()
            .and_then(|path| {
                let mut bytes = Vec::new();
                File::open(path)
                    .ok()?
                    .take((MAX_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)
                    .ok()?;
                if bytes.len() > MAX_BYTES {
                    return None;
                }
                serde_json::from_slice::<Sound>(&bytes)
                    .ok()
                    .filter(|sound| sound.valid())
            })
            .unwrap_or_default();
        Self(Arc::new(Mutex::new(State {
            path,
            sound,
            writing: false,
        })))
    }

    pub fn get(&self) -> Sound {
        self.0.lock().map(|state| state.sound).unwrap_or_default()
    }

    pub fn set(&self, sound: Sound) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        if state.sound == sound || !sound.valid() {
            return;
        }
        state.sound = sound;
        if state.writing || state.path.is_none() {
            return;
        }
        state.writing = true;
        let pending = self.clone();
        // One writer saves the latest value and exits once caught up, as the
        // stream preferences do: dragging a volume slider is one short thread.
        let spawned = thread::Builder::new()
            .name("stream-sound".into())
            .spawn(move || pending.write_pending());
        if spawned.is_err() {
            state.writing = false;
        }
    }

    fn write_pending(&self) {
        loop {
            let (path, sound) = match self.0.lock() {
                Ok(state) => (state.path.clone(), state.sound),
                Err(_) => return,
            };
            if let (Some(path), Ok(bytes)) = (path, serde_json::to_vec(&sound)) {
                let _ = crate::atomic_file::write(&path, &bytes);
            }
            let Ok(mut state) = self.0.lock() else {
                return;
            };
            if state.sound == sound {
                state.writing = false;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};

    fn saved(path: &std::path::Path, wanted: Sound) -> bool {
        for _ in 0..200 {
            if fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Sound>(&bytes).ok())
                == Some(wanted)
            {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn a_new_viewer_hears_the_stream_and_the_last_setting_is_kept() {
        let root = std::env::temp_dir().join(format!("brick-sound-{}", uuid::Uuid::new_v4()));
        let path = root.join("stream-sound.json");
        let store = Store::load_from(Some(path.clone()));
        assert_eq!(
            store.get(),
            Sound {
                muted: false,
                volume: None
            }
        );
        let quiet = Sound {
            muted: false,
            volume: Some(20),
        };
        let muted = Sound {
            muted: true,
            volume: Some(20),
        };
        store.set(quiet);
        store.set(muted);
        assert_eq!(store.get(), muted);
        assert!(saved(&path, muted), "the latest setting reaches the file");
        assert_eq!(Store::load_from(Some(path)).get(), muted);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_damaged_file_starts_from_the_default() {
        let root = std::env::temp_dir().join(format!("brick-sound-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("stream-sound.json");
        for contents in [
            r#"{"muted":true,"volume":101}"#.to_owned(),
            r#"{"muted":"yes"}"#.to_owned(),
            r#"{"muted":true,"volume":20,"cookie":"x"}"#.to_owned(),
            "x".repeat(MAX_BYTES + 1),
        ] {
            fs::write(&path, contents).unwrap();
            assert_eq!(Store::load_from(Some(path.clone())).get(), Sound::default());
        }
        fs::write(&path, r#"{"muted":true,"volume":null}"#).unwrap();
        assert!(Store::load_from(Some(path)).get().muted);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn only_a_real_sound_setting_is_kept() {
        let store = Store::in_memory();
        store.set(Sound {
            muted: true,
            volume: Some(200),
        });
        assert_eq!(store.get(), Sound::default());
        assert_eq!(
            Sound::heard(true, Some(36.6), None),
            Sound {
                muted: true,
                volume: Some(37)
            }
        );
        for stray in [f64::NAN, -1.0, 100.5, f64::INFINITY] {
            assert_eq!(Sound::heard(false, Some(stray), Some(40)).volume, Some(40));
        }
        assert_eq!(Sound::heard(false, None, None).volume, None);
        assert_eq!(Sound::default().arguments(), "false, null");
        assert_eq!(
            Sound {
                muted: true,
                volume: Some(5)
            }
            .arguments(),
            "true, 5"
        );
    }
}
