//! Files that are opened from the Finder. They do not arrive as arguments of the program but
//! as a message to the application's delegate, also when it is already running.

use std::path::PathBuf;
use std::sync::OnceLock;

use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSArray, NSURL};

type Handler = Box<dyn Fn(Vec<PathBuf>) + Send + Sync>;
static HANDLER: OnceLock<Handler> = OnceLock::new();

/// Calls `handler` on the main thread with files that the user opens. The delegate belongs to
/// the window library, which ignores this message, so the method is added to its class.
///
/// Call this once on the main thread, before the event loop runs. Returns `false` if there is
/// no delegate yet.
pub fn on_open(handler: impl Fn(Vec<PathBuf>) + Send + Sync + 'static) -> bool {
    let Some(main) = MainThreadMarker::new() else {
        return false;
    };
    let app = NSApplication::sharedApplication(main);
    let Some(delegate) = app.delegate() else {
        return false;
    };
    if HANDLER.set(Box::new(handler)).is_err() {
        return false;
    }
    let delegate: &AnyObject = (*delegate).as_ref();
    let method: extern "C-unwind" fn(&AnyObject, Sel, &AnyObject, &NSArray<NSURL>) = open_urls;
    // SAFETY: the function has the parameters that the types describe: no result, the object
    // and selector of every method, and two objects. The class is live, and nothing else adds
    // this method.
    unsafe {
        let method = std::mem::transmute::<
            extern "C-unwind" fn(&AnyObject, Sel, &AnyObject, &NSArray<NSURL>),
            Imp,
        >(method);
        let class = std::ptr::from_ref(delegate.class()).cast_mut();
        class_addMethod(
            class,
            sel!(application:openURLs:),
            method,
            c"v@:@@".as_ptr(),
        )
        .as_bool()
    }
}

extern "C-unwind" fn open_urls(
    _delegate: &AnyObject,
    _selector: Sel,
    _app: &AnyObject,
    urls: &NSArray<NSURL>,
) {
    let files: Vec<PathBuf> = urls.iter().filter_map(|url| url.to_file_path()).collect();
    if let Some(handler) = HANDLER.get()
        && !files.is_empty()
    {
        handler(files);
    }
}
