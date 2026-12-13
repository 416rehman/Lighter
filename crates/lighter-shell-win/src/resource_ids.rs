//! Resource ids shared by the build script (which embeds the icons) and the DLL (which names
//! them in `GetIcon`). Compiled into both through `#[path]`.

/// Icon group drawn in `primary_ink`, for dark menus.
pub const ICON_LIGHT_INK: u16 = 101;
/// Icon group drawn in `canvas_base`, for light menus.
pub const ICON_DARK_INK: u16 = 102;
