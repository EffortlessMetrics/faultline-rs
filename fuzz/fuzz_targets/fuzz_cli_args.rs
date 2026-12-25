#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Standalone model of argument splitting; does not exercise faultline-rs or clap.
    if let Ok(s) = std::str::from_utf8(data) {
        let args: Vec<&str> = s.split_whitespace().collect();
        if args.is_empty() {
            return;
        }
        for arg in &args {
            let _ = arg.starts_with("--");
            let _ = arg.split_once('=');
        }
    }
});
