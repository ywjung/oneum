//! The sound settings that go with an output device, as the player applies them: the
//! equalizer, the headphone correction, crossfeed and virtual speakers, the room
//! correction, and how the device itself is used. One set is shared by all devices;
//! a device the listener gave settings of its own has those instead (see
//! `app::settings::SoundSettings`, which is what is kept of them).
use crate::audio::room::Impulse;
use crate::audio::{Crossfeed, EqSettings, OutputSettings, PeqProfile};
use std::sync::Arc;

/// One set of sound settings, with everything it names looked up: the profile itself
/// and not its name, the room's response and not whether it is switched on.
#[derive(Debug, Clone, Default)]
pub struct Sound {
    pub eq: EqSettings,
    pub correction: Option<PeqProfile>,
    pub crossfeed: Crossfeed,
    pub spatial: bool,
    pub output: OutputSettings,
    pub room: Option<Arc<Impulse>>,
}

impl PartialEq for Sound {
    fn eq(&self, other: &Self) -> bool {
        self.eq == other.eq
            && self.correction == other.correction
            && self.crossfeed == other.crossfeed
            && self.spatial == other.spatial
            && self.output == other.output
            && same_room(self.room.as_ref(), other.room.as_ref())
    }
}

/// Whether two room corrections are one: the same response in memory. (There is one
/// response at a time, read once; comparing seconds of samples for every look at the
/// settings would be work for nothing.)
pub fn same_room(a: Option<&Arc<Impulse>>, b: Option<&Arc<Impulse>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

/// The sound settings of all devices: those that are shared, and those of the devices
/// that have their own (by the device's id).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sounds {
    pub shared: Sound,
    pub own: Vec<(String, Sound)>,
}

impl Sounds {
    /// Sounds in which every device has `shared`.
    pub fn shared_by_all(shared: Sound) -> Self {
        Self {
            shared,
            own: Vec::new(),
        }
    }

    /// The settings a device plays with: its own where it has them, else the shared
    /// ones. (No device at all: the shared ones.)
    pub fn of(&self, device: Option<&str>) -> &Sound {
        device
            .and_then(|id| self.own.iter().find(|(own, _)| own == id))
            .map_or(&self.shared, |(_, sound)| sound)
    }

    /// The same settings, to be changed.
    pub fn of_mut(&mut self, device: Option<&str>) -> &mut Sound {
        match device.and_then(|id| self.own.iter_mut().find(|(own, _)| own == id)) {
            Some((_, sound)) => sound,
            None => &mut self.shared,
        }
    }

    /// Whether a device has settings of its own.
    pub fn has_own(&self, device: &str) -> bool {
        self.own.iter().any(|(own, _)| own == device)
    }
}

/// An output device as the sound settings know it: by the id the system gives it,
/// and with the name it is shown by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundDevice {
    pub id: String,
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_has_its_own_settings_or_the_shared_ones() {
        let shared = Sound {
            crossfeed: Crossfeed::Light,
            ..Sound::default()
        };
        let dac = Sound {
            spatial: true,
            ..Sound::default()
        };
        let sounds = Sounds {
            shared: shared.clone(),
            own: vec![("dac".to_string(), dac.clone())],
        };
        assert_eq!(sounds.of(Some("dac")), &dac);
        assert_eq!(sounds.of(Some("speakers")), &shared);
        assert_eq!(sounds.of(None), &shared);
        assert!(sounds.has_own("dac") && !sounds.has_own("speakers"));
        let mut changed = sounds.clone();
        for device in [Some("dac"), Some("speakers"), None] {
            assert_eq!(changed.of_mut(device), sounds.of(device));
        }
    }
}
