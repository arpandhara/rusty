//! Deterministic fuzz smoke coverage.
//!
//! `cargo-fuzz` targets live in `fuzz/` and run on nightly. This test feeds a
//! generated corpus through the same entry points so the default `cargo test`
//! gate catches panics and hangs without requiring a nightly toolchain or a
//! long-running fuzzer.

use kg::mcp::protocol::{MAX_REQUEST_BYTES, parse_request, read_frame};
use kg::{
    CodeEdge, CodeEntityNode, EdgeKind, NodeKind, SourceSpan, SymbolUri, decode_record,
    encode_record, parse_changed_paths, parse_git_status,
};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value >> 12;
        value ^= value << 25;
        value ^= value >> 27;
        self.0 = value;
        value.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next() % upper as u64) as usize
        }
    }

    fn bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.below(max_len.saturating_add(1));
        (0..len).map(|_| self.next() as u8).collect()
    }
}

fn sample_edge() -> CodeEdge {
    let source = SymbolUri::new("fuzz", "src/a.rs", None, "a", "fn").unwrap();
    let target = SymbolUri::new("fuzz", "src/b.rs", Some("B"), "b", "fn").unwrap();
    CodeEdge::new(source, target, EdgeKind::Calls)
        .with_confidence(0.75)
        .unwrap()
        .with_call_site(SourceSpan::new(1, 0, 1, 10, 0, 10).unwrap())
}

fn sample_node() -> CodeEntityNode {
    let uri = SymbolUri::new("fuzz", "src/a.rs", None, "a", "fn").unwrap();
    CodeEntityNode::try_new(
        uri,
        "a",
        NodeKind::Function,
        "src/a.rs",
        "rust",
        SourceSpan::zero(),
    )
    .unwrap()
}

#[test]
fn codec_survives_random_and_mutated_bytes() {
    let mut rng = Rng::new(0x1234_5678_9abc_def0);
    let valid_edge = encode_record(&sample_edge()).unwrap();
    let valid_node = encode_record(&sample_node()).unwrap();

    for _ in 0..4_000 {
        let random = rng.bytes(512);
        let _ = decode_record::<CodeEdge>(&random);
        let _ = decode_record::<CodeEntityNode>(&random);

        let mut mutated = if rng.below(2) == 0 {
            valid_edge.clone()
        } else {
            valid_node.clone()
        };
        if !mutated.is_empty() {
            let index = rng.below(mutated.len());
            mutated[index] ^= 1 << rng.below(8);
        }
        let _ = decode_record::<CodeEdge>(&mutated);
        let _ = decode_record::<CodeEntityNode>(&mutated);

        if mutated.len() > 1 {
            let cut = rng.below(mutated.len());
            let _ = decode_record::<CodeEdge>(&mutated[..cut]);
            let _ = decode_record::<CodeEntityNode>(&mutated[..cut]);
        }
    }

    // Oversized input must be rejected before decoding.
    let oversized = vec![0u8; kg::MAX_RECORD_BYTES as usize + 1];
    assert!(decode_record::<CodeEdge>(&oversized).is_err());
}

#[test]
fn uri_and_vcs_parsers_survive_random_text() {
    let mut rng = Rng::new(0x0bad_c0de_dead_beef);

    for _ in 0..4_000 {
        let bytes = rng.bytes(256);
        let text = String::from_utf8_lossy(&bytes);

        if let Ok(uri) = text.parse::<SymbolUri>() {
            let reparsed: SymbolUri = uri.as_str().parse().unwrap();
            assert_eq!(reparsed, uri);
        }

        let _ = parse_git_status(&text);
        let _ = parse_changed_paths(&text);
    }
}

#[test]
fn mcp_framing_survives_random_and_mutated_requests() {
    fn exercise(input: &[u8], chunk: usize) {
        let mut reader = std::io::BufReader::with_capacity(chunk, input);
        let mut frame = Vec::new();
        while let Some(result) = read_frame(&mut reader, &mut frame).unwrap() {
            result.unwrap();
            if let Ok(text) = std::str::from_utf8(&frame) {
                let _ = parse_request(text);
            }
        }
    }
    let mut rng = Rng::new(0xfeed_face_cafe_1234);
    let templates = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":"a","method":"tools/list","params":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"kg_get_overview","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
    ];

    for _ in 0..4_000 {
        let bytes = rng.bytes(512);
        exercise(&bytes, 1 + rng.below(128));

        let mut mutated = templates[rng.below(templates.len())].as_bytes().to_vec();
        if !mutated.is_empty() {
            let index = rng.below(mutated.len());
            mutated[index] = rng.next() as u8;
        }
        exercise(&mutated, 1 + rng.below(128));
    }

    // Even valid JSON must be rejected by the transport above the limit.
    let oversized = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"x","params":{{"pad":"{}"}}}}"#,
        "a".repeat(MAX_REQUEST_BYTES)
    );
    assert!(
        read_frame(&mut oversized.as_bytes(), &mut Vec::new())
            .unwrap()
            .unwrap()
            .is_err()
    );
}
