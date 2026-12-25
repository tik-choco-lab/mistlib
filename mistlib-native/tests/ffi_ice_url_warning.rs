//! A host that configures a TURN URL native peers cannot use is told so through
//! the log callback, even though engine logs are off by default.

use mistlib::ffi::{init_with_config, register_log_callback, set_config};
use mistlib::logging::LOG_WARN;
use std::sync::Mutex;

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" fn on_log(level: u32, ptr: *const u8, len: usize) {
    let line = unsafe { std::slice::from_raw_parts(ptr, len) };
    let line = String::from_utf8_lossy(line).into_owned();
    if level == LOG_WARN && line.starts_with("iceServers: ") {
        WARNINGS.lock().unwrap().push(line);
    }
}

fn ice_servers(url: &str) -> String {
    format!(r#"{{"iceServers":[{{"urls":["{url}"],"username":"user","credential":"dummy"}}]}}"#)
}

fn init(json: &str) -> Vec<String> {
    let id = "ice-url-warning";
    assert!(unsafe { init_with_config(id.as_ptr(), id.len(), json.as_ptr(), json.len()) });
    std::mem::take(&mut WARNINGS.lock().unwrap())
}

fn set(json: &str) -> Vec<String> {
    unsafe { set_config(json.as_ptr(), json.len()) };
    std::mem::take(&mut WARNINGS.lock().unwrap())
}

#[test]
fn unsupported_turn_urls_reach_the_log_callback_when_configured() {
    // Engine logging is set up on first use and reads this once.
    std::env::remove_var("RUST_LOG");
    register_log_callback(Some(on_log));

    let warnings = init(&ice_servers(
        "turns:user:dummy@turn.example.com:5349?transport=udp",
    ));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("iceServers: turn.example.com:5349?transport=udp: "));
    assert!(warnings[0].contains("DTLS"));

    // Other settings do not repeat it; changed servers are checked again.
    assert!(set(r#"{"aoiRange":20.0}"#).is_empty());
    assert_eq!(set(&ice_servers("turn:[2001:db8::1]:3478")).len(), 1);
    assert!(set(&ice_servers("turns:turn.example.com:5349")).is_empty());
    assert!(set(&ice_servers("turn:turn.example.com:3478")).is_empty());

    register_log_callback(None);
}
