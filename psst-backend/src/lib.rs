//! Los datos en disco (`~/.cache/psst-tui/`) y el bus MPRIS conservan el nombre "psst-tui" a propósito: cambiarlo pierde cachés y rompe `playerctl -p psst-tui`.

#[macro_use]
extern crate rust_i18n;

rust_i18n::i18n!("../locales", fallback = "en");

pub mod actions;
pub mod config;
pub mod cover;
pub mod housekeeping;
pub mod library;
pub mod logfile;
pub mod login;
pub mod lyrics;
pub mod mpris;
pub mod net;
pub mod playback;
pub mod playlist_order;
pub mod resume;
pub mod romanize;
pub mod search;
pub mod settings;
pub mod shuffle_history;
pub mod sysvolume;
pub mod track_meta;
pub mod translate;
pub mod updates;
pub mod words;

#[cfg(test)]
mod i18n_tests;
