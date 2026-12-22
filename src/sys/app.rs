use std::path::PathBuf;

use objc2_core_foundation::{CGRect, CGSize};
use serde::{Deserialize, Serialize};

pub use rift_sys::app::*;

use super::geometry::CGRectDef;
use super::window_server::{WindowServerId, WindowServerInfo, window_snapshot};
use crate::sys::axuielement::{
    AX_STANDARD_WINDOW_SUBROLE, AX_WINDOW_ROLE, AXUIElement, Error as AxError,
};

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WindowInfo {
    #[serde(default)]
    pub has_native_tabs: bool,
    pub is_standard: bool,
    #[serde(default)]
    pub is_root: bool,
    #[serde(default)]
    pub is_minimized: bool,
    #[serde(default)]
    pub is_resizable: bool,
    pub title: String,
    #[serde(with = "CGRectDef")]
    pub frame: CGRect,
    #[serde(skip)]
    pub min_size: Option<CGSize>,
    #[serde(skip)]
    pub max_size: Option<CGSize>,
    pub sys_id: Option<WindowServerId>,
    pub bundle_id: Option<String>,
    pub path: Option<PathBuf>,
    pub ax_role: Option<String>,
    pub ax_subrole: Option<String>,
    #[serde(default)]
    pub(crate) ignores_mouse_events: bool,
}

pub(crate) struct AxWindowObservation {
    pub info: WindowInfo,
    pub server_info: Option<WindowServerInfo>,
    pub parent_id: Option<WindowServerId>,
}

/// A successful native identity shared only while processing one owned AX element.
/// Failures remain retryable, including within the same inventory transaction.
#[derive(Default)]
pub(crate) struct NativeWindowIdentity(Option<WindowServerId>);

impl NativeWindowIdentity {
    pub(crate) fn resolve(
        &mut self,
        query: impl FnOnce() -> Option<WindowServerId>,
    ) -> Option<WindowServerId> {
        if let Some(id) = self.0 {
            return Some(id);
        }
        let resolved = query();
        // Zero is not cached: the element is not registered without a native
        // id, and a later lookup may still acquire one.
        self.0 = resolved.filter(|id| id.as_nonzero().is_some());
        resolved
    }
}

impl WindowInfo {
    pub fn from_ax_element(
        element: &AXUIElement,
        server_info_hint: Option<WindowServerInfo>,
    ) -> Result<(Self, Option<WindowServerInfo>), AxError> {
        let observation = Self::from_ax_element_with_identity(
            element,
            server_info_hint,
            &mut NativeWindowIdentity::default(),
        )?;
        Ok((observation.info, observation.server_info))
    }

    pub(crate) fn from_ax_element_with_identity(
        element: &AXUIElement,
        server_info_hint: Option<WindowServerInfo>,
        identity: &mut NativeWindowIdentity,
    ) -> Result<AxWindowObservation, AxError> {
        let super::axuielement::WindowAttributes {
            frame,
            role,
            subrole,
            minimized: is_minimized,
            title,
        } = element.window_attributes()?;
        let is_window = role == AX_WINDOW_ROLE;
        let is_standard = is_window && subrole == AX_STANDARD_WINDOW_SUBROLE;

        let ax_role = Some(role);
        let ax_subrole = Some(subrole);

        let server_info_hint = server_info_hint.filter(|info| info.id.as_nonzero().is_some());
        let id = server_info_hint
            .map(|info| info.id)
            .or_else(|| identity.resolve(|| WindowServerId::try_from(element).ok()));
        let is_resizable = element.can_resize().unwrap_or(true);

        let (snapshot, attributes) = server_info_hint
            .map(|info| (Some(info), info.attributes))
            .or_else(|| id.and_then(window_snapshot))
            .unwrap_or_default();
        // Non-window AX elements still require a peer supplied by the caller.
        let server_info = if is_window {
            snapshot
        } else {
            server_info_hint
        };
        let (bundle_id, path) = if is_window && let Some(info) = server_info {
            bundle_info_for_pid(info.pid)
        } else {
            (None, None)
        };
        let info = WindowInfo {
            has_native_tabs: is_standard && element.has_native_tabs(),
            is_standard,
            is_root: attributes.parent.is_none(),
            is_minimized,
            is_resizable,
            min_size: server_info.map(|info| info.min_frame),
            max_size: server_info.map(|info| info.max_frame),
            title,
            frame,
            sys_id: id,
            bundle_id,
            path,
            ax_role,
            ax_subrole,
            ignores_mouse_events: attributes.ignores_events(),
        };

        Ok(AxWindowObservation {
            info,
            server_info,
            parent_id: attributes.parent,
        })
    }
}

impl TryFrom<&AXUIElement> for WindowInfo {
    type Error = AxError;

    fn try_from(element: &AXUIElement) -> Result<Self, AxError> {
        WindowInfo::from_ax_element(element, None).map(|(info, _)| info)
    }
}

#[cfg(test)]
mod native_identity_tests {
    use super::*;

    #[test]
    fn inventory_identity_queries_success_once_and_new_pass_queries_again() {
        let mut calls = 0;
        for _ in 0..2 {
            let mut identity = NativeWindowIdentity::default();
            for _ in 0..4 {
                assert_eq!(
                    identity.resolve(|| {
                        calls += 1;
                        Some(WindowServerId::new(42))
                    }),
                    Some(WindowServerId::new(42))
                );
            }
        }
        assert_eq!(calls, 2);
    }

    #[test]
    fn inventory_identity_retries_failure_and_zero_before_sharing_success() {
        let mut identity = NativeWindowIdentity::default();
        let mut responses = [
            None,
            Some(WindowServerId::new(0)),
            Some(WindowServerId::new(42)),
        ]
        .into_iter();
        assert_eq!(identity.resolve(|| responses.next().unwrap()), None);
        assert_eq!(
            identity.resolve(|| responses.next().unwrap()),
            Some(WindowServerId::new(0))
        );
        assert_eq!(
            identity.resolve(|| responses.next().unwrap()),
            Some(WindowServerId::new(42))
        );
        assert_eq!(
            identity.resolve(|| panic!("successful identity must be reused")),
            Some(WindowServerId::new(42))
        );
        assert!(responses.next().is_none());
    }
}

/// Self-targeted AppKit windows have reliable local focus state even when
/// process activation notifications lag. A sheet belongs to its parent target.
pub(crate) fn is_own_window_focused(window: crate::actor::app::WindowId) -> bool {
    if window.pid != std::process::id() as crate::actor::app::pid_t {
        return false;
    }
    let Some(main_thread) = objc2::MainThreadMarker::new() else {
        return false;
    };
    let app = objc2_app_kit::NSApplication::sharedApplication(main_thread);
    if !app.isActive() {
        return false;
    }
    let Some(key) = app.keyWindow() else {
        return false;
    };
    key.windowNumber() == window.idx.get() as isize
        || key
            .sheetParent()
            .is_some_and(|parent| parent.windowNumber() == window.idx.get() as isize)
}

pub(crate) fn is_ax_transient(info: &WindowInfo) -> bool {
    info.ax_role.as_deref().is_some_and(|role| role != "AXWindow")
        || (matches!(
            info.ax_subrole.as_deref(),
            Some("AXDialog" | "AXSystemDialog" | "AXSheet")
        ) && !is_ibkr_desktop_dialog(info))
}

pub(crate) fn is_ibkr_desktop_dialog(info: &WindowInfo) -> bool {
    let max = info.max_size.unwrap_or(info.frame.size);
    let min = info.min_size.unwrap_or(info.frame.size);
    info.ax_role.as_deref() == Some("AXWindow")
        && info.ax_subrole.as_deref() == Some("AXDialog")
        && info
            .bundle_id
            .as_deref()
            .is_some_and(|id| id.starts_with("com.install4j.") || id == "com.azul.zulu.java")
        && info.path.as_ref().and_then(|p| p.to_str()).is_some_and(|p| {
            p.as_bytes().windows(14).any(|s| s.eq_ignore_ascii_case(b"ibkr%20desktop"))
                || p.as_bytes().windows(12).any(|s| s.eq_ignore_ascii_case(b"ibkr desktop"))
        })
        && (max.width >= 1200.0
            || max.height >= 900.0
            || min.width >= 1000.0
            || info.frame.size.width >= 1200.0
            || info.frame.size.height >= 900.0)
}
