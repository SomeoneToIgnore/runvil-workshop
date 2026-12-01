//! The Windows WebView2 bridge: Explorer path drops and the microphone
//! permission grant, over raw COM.
//!
//! The page cannot read real OS paths from an HTML5 drop (Chromium hides
//! them), and the app must not touch the OLE drop target either: Tauri's
//! drag-drop handler registers its own target on the WebView2 child
//! windows before Chromium can, which kills every HTML5 drag-and-drop
//! interaction inside the page (Dockview panel drags included), and once
//! Chromium does register, its target sits in the msedgewebview2 browser
//! process, so it cannot be wrapped from this process at all - a window
//! property holding another process's interface pointer is not callable
//! here.
//!
//! WebView2 has a supported channel for this: on a drop the page
//! calls `chrome.webview.postMessageWithAdditionalObjects` with the DOM
//! `File` objects, and the desktop app receives each one as an
//! [`ICoreWebView2File`] whose `Path` is the real OS path. [`attach`]
//! subscribes to those messages and feeds the paths into the
//! `runvil:file-drop` dispatch ([`crate::drops`]) the page already
//! listens for.
//!
//! The same subscription pass installs the `PermissionRequested` handler
//! that grants the microphone (and nothing else), replacing wry's
//! `with_permission_handler` from the tao/wry runtime.

use std::path::PathBuf;
use std::sync::mpsc;

use anyhow::Context as _;
use tauri::WebviewWindow;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_MICROPHONE,
    COREWEBVIEW2_PERMISSION_STATE_ALLOW, ICoreWebView2File, ICoreWebView2Settings3,
    ICoreWebView2WebMessageReceivedEventArgs, ICoreWebView2WebMessageReceivedEventArgs2,
};
use webview2_com::{PermissionRequestedEventHandler, WebMessageReceivedEventHandler, take_pwstr};
use windows_core::{Interface as _, PWSTR};

use crate::drops::dispatch_file_drop;

/// The web message the page sends with a drop's `File` objects attached.
/// Every other message on the shared channel is ignored.
const DROP_MESSAGE: &str = "workspace-drop";

/// Subscribes the window's webview to drop messages and permission
/// requests. The message handler reads the dropped paths off the event
/// and queues the `runvil:file-drop` dispatch ([`crate::drops`]) for
/// the next event-loop turn - never inside the callback, where the OLE
/// drop may still be on the stack; the permission handler grants the
/// microphone and leaves every other kind to WebView2's default handling.
///
/// # Errors
/// Returns an error when the webview dispatch or a COM subscription fails;
/// the caller logs it and Explorer drops plus the mic grant degrade,
/// nothing else.
pub(crate) fn attach(window: &WebviewWindow) -> anyhow::Result<()> {
    let window_for_handler = window.clone();
    let (tx, rx) = mpsc::channel();
    window
        .with_webview(move |webview| {
            let result = (|| -> windows_core::Result<()> {
                let controller = webview.controller();
                // SAFETY: `controller` is the live controller of this window's webview,
                // called on the webview's own thread (with_webview guarantees it), and
                // the generated out-param write is valid by construction.
                let core = unsafe { controller.CoreWebView2()? };

                // WebView2's built-in keyboard shortcuts (Ctrl+=, Ctrl+-, F5, Ctrl+U,
                // etc.) race the app's JS keydown handler. Disabling them here makes
                // the JS handler in shortcuts.ts the sole zoom path.
                // SAFETY: `core` is the live interface supplied by the webview controller,
                // and this call runs on that webview's thread.
                let settings = unsafe { core.Settings()? };
                let settings3: ICoreWebView2Settings3 = settings.cast()?;
                // SAFETY: `settings3` was queried from the live settings interface and is
                // called on the owning webview thread.
                unsafe { settings3.SetAreBrowserAcceleratorKeysEnabled(false)? };

                // Forward the real OS paths of a `workspace-drop` message's attached `File`
                // objects into the page's grant flow. The dispatch is queued onto the next
                // event-loop turn, never run inside the callback: on a real Explorer drop
                // the message can arrive with the OLE drop still on the UI thread's stack,
                // and eval'ing into the page from inside the callback is the reentrancy
                // that hangs the app (WebView2Feedback #2498/#3559).
                let mut token = 0_i64;
                let drop_handler =
                    WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else {
                            return Ok(());
                        };
                        handle_web_message(&args, |paths| {
                            let dispatch_window = window_for_handler.clone();
                            if let Err(error) = window_for_handler.run_on_main_thread(move || {
                                dispatch_file_drop(&dispatch_window, &paths);
                            }) {
                                eprintln!("could not queue the file-drop dispatch: {error}");
                            }
                        });
                        Ok(())
                    }));
                // SAFETY: `core` is live on its owning thread, `drop_handler` outlives the
                // subscription (the webview holds it), and `token` is a valid out-pointer
                // to a stack local.
                unsafe { core.add_WebMessageReceived(&drop_handler, &raw mut token)? };

                // Grant the microphone automatically. Every other permission kind returns
                // without a `SetState` call, keeping WebView2's default handling.
                let permission_handler =
                    PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else {
                            return Ok(());
                        };
                        let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                        // SAFETY: `args` is the live event argument WebView2 handed the handler,
                        // and `kind` is a valid out-pointer to a stack local.
                        unsafe { args.PermissionKind(&raw mut kind) }?;
                        if kind == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE {
                            // SAFETY: `args` is live as above.
                            unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW) }?;
                        }
                        Ok(())
                    }));
                // SAFETY: same preconditions as the drop subscription above.
                unsafe { core.add_PermissionRequested(&permission_handler, &raw mut token) }
            })();
            let _ = tx.send(result);
        })
        .context("dispatch the bridge attach to the webview thread")?;
    rx.recv()
        .context("the webview bridge attach did not answer")?
        .context("attach the WebView2 bridge")
}

/// Handles one web message: when it is the drop message with file
/// attachments, hands their real OS paths to `defer`. The event args die
/// with the callback, so the paths are read here; everything after -
/// above all the eval that dispatches the drop into the page - runs
/// outside the callback, which `defer` must arrange.
fn handle_web_message(
    args: &ICoreWebView2WebMessageReceivedEventArgs,
    defer: impl FnOnce(Vec<PathBuf>),
) {
    if message_string(args).as_deref() == Some(DROP_MESSAGE) {
        let paths = dropped_paths(args);
        if !paths.is_empty() {
            defer(paths);
        }
    }
}

/// The message's string payload, or `None` when the message is not a
/// string (a JSON object posted by some other page code, say).
fn message_string(args: &ICoreWebView2WebMessageReceivedEventArgs) -> Option<String> {
    let mut message = PWSTR::null();
    // SAFETY: `args` is the live event argument, and `message` is a valid
    // out-pointer; on success the returned PWSTR is owned and freed by
    // take_pwstr.
    unsafe { args.TryGetWebMessageAsString(&raw mut message) }.ok()?;
    Some(take_pwstr(message))
}

/// The real OS paths of the message's attached `File` objects. Anything
/// else in the message (a message with no attachments, or attachments of
/// some other type) contributes nothing.
fn dropped_paths(args: &ICoreWebView2WebMessageReceivedEventArgs) -> Vec<PathBuf> {
    // AdditionalObjects arrived with WebView2 runtime 1.0.1518.46 (2022);
    // an older runtime fails the cast and drops degrade gracefully.
    let Ok(args) = args.cast::<ICoreWebView2WebMessageReceivedEventArgs2>() else {
        return Vec::new();
    };
    // SAFETY: `args` is live on the webview's thread; the returned
    // collection pointer is owned by the event and read only here.
    let Ok(objects) = (unsafe { args.AdditionalObjects() }) else {
        return Vec::new();
    };
    let mut count = 0_u32;
    // SAFETY: `objects` is the live collection returned above; `count` is a
    // valid out-pointer to a stack local.
    if unsafe { objects.Count(&raw mut count) }.is_err() {
        return Vec::new();
    }
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        // SAFETY: `objects` is live; `index` is below the count it reported.
        let Ok(object) = (unsafe { objects.GetValueAtIndex(index) }) else {
            continue;
        };
        let Ok(file) = object.cast::<ICoreWebView2File>() else {
            continue;
        };
        let mut path = PWSTR::null();
        // SAFETY: `file` is a live attachment; `path` is a valid
        // out-pointer, and on success the returned PWSTR is owned and freed
        // by take_pwstr.
        if unsafe { file.Path(&raw mut path) }.is_ok() {
            paths.push(PathBuf::from(take_pwstr(path)));
        }
    }
    paths
}

// The clippy expects cover code the #[implement] macro expands in tests.
#[cfg(test)]
#[expect(
    clippy::inline_always,
    clippy::ref_as_ptr,
    reason = "the #[implement] macro expansion in tests triggers these lints"
)]
mod tests {
    use std::path::PathBuf;

    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2File, ICoreWebView2File_Impl, ICoreWebView2ObjectCollectionView,
        ICoreWebView2ObjectCollectionView_Impl, ICoreWebView2WebMessageReceivedEventArgs,
        ICoreWebView2WebMessageReceivedEventArgs_Impl, ICoreWebView2WebMessageReceivedEventArgs2,
        ICoreWebView2WebMessageReceivedEventArgs2_Impl,
    };
    use webview2_com::pwstr_from_str;
    use windows_core::{IUnknown, Interface as _, PWSTR, implement};

    use super::{DROP_MESSAGE, dropped_paths, handle_web_message, message_string};

    /// A fake dropped file holding one path.
    #[implement(ICoreWebView2File)]
    struct FakeFile {
        path: &'static str,
    }

    impl ICoreWebView2File_Impl for FakeFile_Impl {
        fn Path(&self, value: *mut PWSTR) -> windows_core::Result<()> {
            // SAFETY: `value` is the out-pointer the COM caller provided,
            // valid for one write.
            unsafe { *value = pwstr_from_str(self.path) };
            Ok(())
        }
    }

    /// A fake attachment collection.
    #[implement(ICoreWebView2ObjectCollectionView)]
    struct FakeObjects {
        objects: Vec<IUnknown>,
    }

    impl ICoreWebView2ObjectCollectionView_Impl for FakeObjects_Impl {
        fn Count(&self, value: *mut u32) -> windows_core::Result<()> {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "the test fake holds a handful of objects, far below u32::MAX"
            )]
            // SAFETY: `value` is the caller's out-pointer, valid for one write.
            unsafe {
                *value = self.objects.len() as u32;
            }
            Ok(())
        }

        fn GetValueAtIndex(&self, index: u32) -> windows_core::Result<IUnknown> {
            Ok(self.objects[index as usize].clone())
        }
    }

    /// A fake web-message event: a string message (or not) plus optional
    /// attachments, mirroring what postMessageWithAdditionalObjects sends.
    #[implement(
        ICoreWebView2WebMessageReceivedEventArgs,
        ICoreWebView2WebMessageReceivedEventArgs2
    )]
    struct FakeArgs {
        message: Option<&'static str>,
        objects: Vec<IUnknown>,
    }

    impl ICoreWebView2WebMessageReceivedEventArgs_Impl for FakeArgs_Impl {
        fn Source(&self, value: *mut PWSTR) -> windows_core::Result<()> {
            // SAFETY: `value` is the caller's out-pointer, valid for one write.
            unsafe { *value = pwstr_from_str("http://127.0.0.1/") };
            Ok(())
        }

        fn WebMessageAsJson(&self, value: *mut PWSTR) -> windows_core::Result<()> {
            // SAFETY: `value` is the caller's out-pointer, valid for one write.
            unsafe { *value = pwstr_from_str("{}") };
            Ok(())
        }

        fn TryGetWebMessageAsString(&self, value: *mut PWSTR) -> windows_core::Result<()> {
            match self.message {
                Some(message) => {
                    // SAFETY: `value` is the caller's out-pointer, valid for
                    // one write.
                    unsafe { *value = pwstr_from_str(message) };
                    Ok(())
                }
                None => Err(windows_core::Error::from_hresult(windows_core::HRESULT(
                    0x8000_000B_u32.cast_signed(), // E_BOUNDS, what WebView2 answers
                ))),
            }
        }
    }

    impl ICoreWebView2WebMessageReceivedEventArgs2_Impl for FakeArgs_Impl {
        fn AdditionalObjects(&self) -> windows_core::Result<ICoreWebView2ObjectCollectionView> {
            Ok(FakeObjects {
                objects: self.objects.clone(),
            }
            .into())
        }
    }

    fn args_with(
        message: Option<&'static str>,
        objects: Vec<IUnknown>,
    ) -> ICoreWebView2WebMessageReceivedEventArgs {
        FakeArgs { message, objects }.into()
    }

    // `Some(path)` is a file attachment; `None` is a non-file COM attachment.
    type Case = (
        &'static str,
        Option<&'static str>,
        &'static [Option<&'static str>],
        &'static [&'static str],
        bool,
    );

    const CASES: &[Case] = &[
        (
            "drop with files",
            Some(DROP_MESSAGE),
            &[
                Some(r"C:\Users\Vinnie\Documents\project"),
                Some(r"D:\src\notes.md"),
            ],
            &[r"C:\Users\Vinnie\Documents\project", r"D:\src\notes.md"],
            true,
        ),
        (
            "drop skips non-file",
            Some(DROP_MESSAGE),
            &[None, Some(r"C:\only\this\one.txt")],
            &[r"C:\only\this\one.txt"],
            true,
        ),
        (
            "drop only non-file",
            Some(DROP_MESSAGE),
            &[None],
            &[],
            false,
        ),
        ("drop empty", Some(DROP_MESSAGE), &[], &[], false),
        (
            "other message",
            Some("other-message"),
            &[Some(r"D:\src\notes.md")],
            &[r"D:\src\notes.md"],
            false,
        ),
        (
            "non-string with file",
            None,
            &[Some(r"D:\src\notes.md")],
            &[r"D:\src\notes.md"],
            false,
        ),
        ("non-string empty", None, &[], &[], false),
    ];

    fn attachment_object(path: Option<&'static str>) -> IUnknown {
        match path {
            Some(path) => ICoreWebView2File::from(FakeFile { path })
                .cast()
                .unwrap_or_else(|e| panic!("file casts to IUnknown: {e}")),
            None => ICoreWebView2ObjectCollectionView::from(FakeObjects {
                objects: Vec::new(),
            })
            .cast()
            .unwrap_or_else(|e| panic!("collection casts to IUnknown: {e}")),
        }
    }

    #[test]
    fn web_message_handling_cases() {
        for &(label, message, attachments, expected, defers) in CASES {
            let objects = attachments.iter().copied().map(attachment_object).collect();
            let args = args_with(message, objects);
            assert_eq!(
                message_string(&args).as_deref(),
                message,
                "{label}: message"
            );
            let expected: Vec<PathBuf> = expected.iter().map(PathBuf::from).collect();
            assert_eq!(dropped_paths(&args), expected, "{label}: dropped_paths");
            let mut deferred = None;
            handle_web_message(&args, |paths| deferred = Some(paths));
            assert_eq!(deferred, defers.then_some(expected), "{label}: deferred");
        }
    }
}
