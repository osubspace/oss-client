//! Game-side code: art loading, input mapping, drawing and the offline sandbox.

pub mod account;
pub mod art;
pub mod balls;
pub mod blink_log;
pub mod chat;
pub mod default_map;
pub mod flags;
pub mod hud;
pub mod input;
pub mod login;
pub mod lvz;
pub mod online;
pub mod palette;
pub mod remember;
pub mod sandbox;
pub mod settings_ui;
pub mod start_spots;
pub mod statbox;
pub mod view;
pub mod zones;

/// How long an answer waits after a screen of the login changes under the
/// player -- the form coming back after a refusal, a question appearing over
/// the connecting screen: a key or click meant for the screen before, or made
/// before the new one was read, is not an answer to it.
pub const ANSWER_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
