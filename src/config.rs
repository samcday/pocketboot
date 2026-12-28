//! Settings kept in a text file on the boot partition of the default entry.

use std::{
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::bootflow::MountedPartition;

const FILE_NAME: &str = "pocketboot.conf";
const BOOT_ON_CHARGER: &str = "boot-on-charger";

#[derive(Clone, Default)]
pub(crate) struct Settings {
    partition: Arc<Mutex<Option<MountedPartition>>>,
}

impl Settings {
    pub(crate) fn attach(&self, partition: MountedPartition) {
        *self.lock() = Some(partition);
    }

    pub(crate) fn boot_on_charger(&self) -> io::Result<bool> {
        let partition = self.lock();
        let text = attached(&partition)?.read_file(FILE_NAME)?;
        Ok(text.is_some_and(|text| value(&text, BOOT_ON_CHARGER) == Some("on")))
    }

    pub(crate) fn set_boot_on_charger(&self, on: bool) -> io::Result<()> {
        let partition = self.lock();
        let partition = attached(&partition)?;
        let text = partition.read_file(FILE_NAME)?.unwrap_or_default();
        let value = if on { "on" } else { "off" };
        partition.replace_file(FILE_NAME, &with_value(&text, BOOT_ON_CHARGER, value))
    }

    fn lock(&self) -> MutexGuard<'_, Option<MountedPartition>> {
        self.partition
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn attached(partition: &Option<MountedPartition>) -> io::Result<&MountedPartition> {
    partition
        .as_ref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no bootable system found yet"))
}

fn setting(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

/// The last line wins if a setting is there twice.
fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(setting)
        .filter(|(found, _)| *found == key)
        .map(|(_, value)| value)
        .next_back()
}

/// Keeps comments and the settings we don't know.
fn with_value(text: &str, key: &str, value: &str) -> String {
    let mut updated = String::new();
    for line in text.lines() {
        if setting(line).is_none_or(|(found, _)| found != key) {
            updated.push_str(line);
            updated.push('\n');
        }
    }
    updated.push_str(&format!("{key}={value}\n"));
    updated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_settings() {
        let text = "# boot-on-charger=off\n\nother = 1\n boot-on-charger = on \n";

        assert_eq!(value(text, BOOT_ON_CHARGER), Some("on"));
        assert_eq!(value(text, "missing"), None);
        assert_eq!(value("a=1\na=2\n", "a"), Some("2"));
    }

    #[test]
    fn changes_one_setting_and_keeps_the_rest() {
        let text = "# comment\nboot-on-charger=on\nother=1";

        assert_eq!(
            with_value(text, BOOT_ON_CHARGER, "off"),
            "# comment\nother=1\nboot-on-charger=off\n"
        );
        assert_eq!(
            with_value("", BOOT_ON_CHARGER, "on"),
            "boot-on-charger=on\n"
        );
    }
}
