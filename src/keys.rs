//! Hardware buttons and the evdev key codes they send.

const KEY_HOME: u16 = 0x66;
const KEY_HOMEPAGE: u16 = 0xac;
pub(crate) const KEY_VOLUMEDOWN: u16 = 0x72;
pub(crate) const KEY_VOLUMEUP: u16 = 0x73;
pub(crate) const KEY_POWER: u16 = 0x74;

/// Size of an evdev key bitmap that covers every button.
pub(crate) const KEY_BITS_BYTES: usize = KEY_HOMEPAGE as usize / 8 + 1;

/// Named after what it does in the menu, as several keys can do the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Button {
    Previous,
    Next,
    Power,
}

impl Button {
    pub(crate) const ALL: [Self; 3] = [Self::Previous, Self::Next, Self::Power];

    pub(crate) fn keys(self) -> &'static [u16] {
        match self {
            Self::Previous => &[KEY_VOLUMEUP],
            Self::Next => &[KEY_VOLUMEDOWN, KEY_HOME, KEY_HOMEPAGE],
            Self::Power => &[KEY_POWER],
        }
    }

    pub(crate) fn from_key(code: u16) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|button| button.keys().contains(&code))
    }
}
