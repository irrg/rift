// credits
// https://github.com/koekeishiya/yabai/blob/d55a647913ab72d8d8b348bee2d3e59e52ce4a5d/src/misc/extern.h.

//! The private calls the Accessibility layer needs. `rift-wm`'s `skylight`
//! module re-exports these beside the rest of SkyLight.

use objc2_application_services::{AXError, AXUIElement};
use objc2_core_foundation::{CFData, CGRect};
use objc2_core_graphics::CGWindowID;

#[allow(non_camel_case_types)]
pub type cid_t = i32;

unsafe extern "C" {
    pub fn _AXUIElementGetWindow(elem: *mut AXUIElement, wid: *mut CGWindowID) -> AXError;
    pub fn _AXUIElementCreateWithRemoteToken(data: *mut CFData) -> *mut AXUIElement;

    pub fn CGSGetWindowBounds(cid: cid_t, wid: u32, frame: *mut CGRect) -> i32;
}
