//! Building blocks every surface shares: colour roles, metrics, formatters
//! and widgets. Depends on the theme and nothing else of the app, so no
//! feature module is ever a reason to reach into another feature.

pub(crate) mod anchor;
pub(crate) mod button;
pub(crate) mod chrome;
pub(crate) mod color;
pub(crate) mod dismiss;
pub(crate) mod edge_fade;
pub(crate) mod feedback;
pub(crate) mod format;
pub(crate) mod glass;
pub(crate) mod live;
pub(crate) mod titlebar;
pub(crate) mod widgets;
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) mod window_chrome;

pub(crate) use anchor::*;
pub(crate) use button::*;
pub(crate) use chrome::*;
pub(crate) use color::*;
pub(crate) use dismiss::*;
pub(crate) use edge_fade::*;
pub(crate) use feedback::*;
pub(crate) use format::*;
pub(crate) use glass::*;
pub(crate) use titlebar::*;
pub(crate) use widgets::*;
