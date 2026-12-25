//! A host that asks for QMux from a build without it is told so through the log
//! callback, even though engine logs are off by default. Other builds stay quiet.

use mistlib::ffi::{init_with_config, register_log_callback, set_config};
use mistlib::logging::LOG_WARN;
use std::sync::Mutex;

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" fn on_log(level: u32, ptr: *const u8, len: usize) {
    let line = unsafe { std::slice::from_raw_parts(ptr, len) };
    let line = String::from_utf8_lossy(line).into_owned();
    if level == LOG_WARN && line.starts_with("webrtcQmux: ") {
        WARNINGS.lock().unwrap().push(line);
    }
}

fn warnings_after_init(json: &str) -> usize {
    let id = "qmux-warning";
    assert!(unsafe { init_with_config(id.as_ptr(), id.len(), json.as_ptr(), json.len()) });
    std::mem::take(&mut *WARNINGS.lock().unwrap()).len()
}

fn warnings_after_set(json: &str) -> usize {
    unsafe { set_config(json.as_ptr(), json.len()) };
    std::mem::take(&mut *WARNINGS.lock().unwrap()).len()
}

#[test]
fn missing_qmux_reaches_the_log_callback_when_configured() {
    // Engine logging is set up on first use and reads this once.
    std::env::remove_var("RUST_LOG");
    register_log_callback(Some(on_log));
    let expected = usize::from(!cfg!(feature = "qmux"));

    assert_eq!(warnings_after_init("{}"), 0);
    assert_eq!(warnings_after_set(r#"{"webrtcQmux":true}"#), expected);
    // Other settings do not repeat it; turning it on again does.
    assert_eq!(warnings_after_set(r#"{"aoiRange":20.0}"#), 0);
    assert_eq!(warnings_after_set(r#"{"webrtcQmux":false}"#), 0);
    assert_eq!(warnings_after_set(r#"{"webrtcQmux":true}"#), expected);
    assert_eq!(warnings_after_init(r#"{"webrtcQmux":true}"#), expected);

    register_log_callback(None);
}
