#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut reader = std::io::BufReader::with_capacity(127, data);
    let mut frame = Vec::new();
    while let Some(result) = kg::mcp::protocol::read_frame(&mut reader, &mut frame).unwrap() {
        assert!(frame.len() <= kg::mcp::protocol::MAX_REQUEST_BYTES + 1);
        if result.is_ok()
            && let Ok(text) = std::str::from_utf8(&frame)
        {
            let _ = kg::mcp::protocol::parse_request(text);
        }
    }
});
