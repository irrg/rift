//! Running apps: the regular ones, their bundle info, and the ones still
//! launching (observed until they are ready). `rift-wm`'s `app` module
//! re-exports this beside its window descriptions.

use std::ffi::c_void;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;

pub use nix::libc::pid_t;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, define_class, exception, msg_send};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString, ns_string};
use serde::{Deserialize, Serialize};

const NS_KEY_VALUE_OBSERVING_OPTION_INITIAL: usize = 1 << 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LaunchProperty {
    ActivationPolicy,
    FinishedLaunching,
}

impl LaunchProperty {
    fn key(self) -> &'static NSString {
        match self {
            Self::ActivationPolicy => ns_string!("activationPolicy"),
            Self::FinishedLaunching => ns_string!("finishedLaunching"),
        }
    }

    fn is_ready(self, app: &NSRunningApplication) -> bool {
        match self {
            Self::ActivationPolicy => {
                app.activationPolicy() == NSApplicationActivationPolicy::Regular
            }
            Self::FinishedLaunching => app.isFinishedLaunching(),
        }
    }
}

struct ApplicationObserverIvars {
    app: Retained<NSRunningApplication>,
    property: LaunchProperty,
    ready: Box<dyn Fn() + Send + Sync>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[ivars = ApplicationObserverIvars]
    struct ApplicationObserver;

    impl ApplicationObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value(
            &self,
            _key_path: Option<&NSString>,
            _object: Option<&AnyObject>,
            _change: Option<&AnyObject>,
            _context: *mut c_void,
        ) {
            let ivars = self.ivars();
            if ivars.property.is_ready(&ivars.app) {
                (ivars.ready)();
            }
        }
    }

    unsafe impl NSObjectProtocol for ApplicationObserver {}
);

/// Observes one launch prerequisite until the controller advances or discards the launch.
pub struct ApplicationObservation(Retained<ApplicationObserver>);

impl ApplicationObservation {
    pub fn new(
        app: Retained<NSRunningApplication>,
        property: LaunchProperty,
        ready: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let observer = ApplicationObserver::alloc().set_ivars(ApplicationObserverIvars {
            app,
            property,
            ready: Box::new(ready),
        });
        let observer: Retained<ApplicationObserver> = unsafe { msg_send![super(observer), init] };
        let ivars = observer.ivars();
        unsafe {
            let _: () = msg_send![
                &*ivars.app,
                addObserver: &*observer,
                forKeyPath: property.key(),
                options: NS_KEY_VALUE_OBSERVING_OPTION_INITIAL,
                context: std::ptr::null_mut::<c_void>()
            ];
        }
        Self(observer)
    }
}

impl Drop for ApplicationObservation {
    fn drop(&mut self) {
        let ivars = self.0.ivars();
        let _ = exception::catch(AssertUnwindSafe(|| unsafe {
            let _: () = msg_send![
                &*ivars.app,
                removeObserver: &*self.0,
                forKeyPath: ivars.property.key(),
                context: std::ptr::null_mut::<c_void>()
            ];
        }));
    }
}

pub fn running_apps(bundle: Option<String>) -> impl Iterator<Item = (pid_t, AppInfo)> {
    NSWorkspace::sharedWorkspace()
        .runningApplications()
        .into_iter()
        .filter_map(move |app| {
            let pid = app.pid();
            if pid <= 0 {
                return None;
            }
            let info = AppInfo::from(&*app);
            if let Some(filter) = &bundle
                && !info.bundle_id.as_deref().is_some_and(|id| id.contains(filter))
            {
                return None;
            }
            if app.activationPolicy() != NSApplicationActivationPolicy::Regular
                && info.bundle_id.as_deref() != Some("com.apple.loginwindow")
            {
                return None;
            }
            Some((pid, info))
        })
}

/// Check one bundle identity without producing a process inventory.
///
/// Persistence uses this only to decide whether a stale saved window still has a running
/// application whose AX discovery may provide a fuzzy match.
pub fn is_bundle_running(bundle_id: &str) -> bool {
    !NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id))
        .is_empty()
}

pub trait NSRunningApplicationExt {
    fn with_process_id(pid: pid_t) -> Option<Retained<Self>>;
    fn pid(&self) -> pid_t;
    fn bundle_id(&self) -> Option<Retained<NSString>>;
    fn localized_name(&self) -> Option<Retained<NSString>>;
}

impl NSRunningApplicationExt for NSRunningApplication {
    fn with_process_id(pid: pid_t) -> Option<Retained<Self>> {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
    }

    fn pid(&self) -> pid_t { self.processIdentifier() }

    fn bundle_id(&self) -> Option<Retained<NSString>> { self.bundleIdentifier() }

    fn localized_name(&self) -> Option<Retained<NSString>> { self.localizedName() }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct AppInfo {
    pub bundle_id: Option<String>,
    pub localized_name: Option<String>,
}

impl From<&NSRunningApplication> for AppInfo {
    fn from(app: &NSRunningApplication) -> Self {
        AppInfo {
            bundle_id: app.bundle_id().as_deref().map(ToString::to_string),
            localized_name: app.localized_name().as_deref().map(ToString::to_string),
        }
    }
}

pub fn bundle_info_for_pid(pid: pid_t) -> (Option<String>, Option<PathBuf>) {
    NSRunningApplication::with_process_id(pid)
        .map(|app| {
            let bundle_id = app.bundle_id().as_deref().map(|b| b.to_string());
            let path = app.bundleURL().as_ref().and_then(|url| {
                let abs_str = url.absoluteString();
                abs_str.as_deref().map(|s| PathBuf::from(s.to_string()))
            });
            (bundle_id, path)
        })
        .unwrap_or((None, None))
}
