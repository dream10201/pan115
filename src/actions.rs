//! Application-wide commands.

use gpui_kit::{App, KeyBinding, actions};

actions!(pan115, [SignOut, ToggleTheme, Quit]);

/// The platform's primary shortcut modifier: Command on macOS, Control elsewhere.
#[cfg(target_os = "macos")]
macro_rules! primary {
    ($key:literal) => {
        concat!("cmd-", $key)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! primary {
    ($key:literal) => {
        concat!("ctrl-", $key)
    };
}
pub(crate) use primary;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(primary!("q"), Quit, None)]);
    cx.on_action(|_: &Quit, cx| cx.quit());
}
