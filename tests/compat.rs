use bytes::BytesMut;
use fast_context_mcp_rs::*;
use prost::Message;
const STREAM: &[u8] = include_bytes!("fixtures/stream.bin");
const GZIP: &[u8] = include_bytes!("fixtures/gzip.bin");
const PLAIN: &[u8] = include_bytes!("fixtures/plain.bin");

#[test]
fn node_requests() {
    let auth = include_bytes!("fixtures/GetUserJwt.bin");
    let rate = include_bytes!("fixtures/CheckUserMessageRateLimit.bin");
    let jwt = JwtRequest::decode(&auth[..]).unwrap();
    assert_eq!(jwt.metadata.key, "fixture-key");
    assert!(jwt.metadata.jwt.is_none());
    assert_eq!(jwt.encode_to_vec(), auth);
    let limit = RateRequest::decode(&rate[..]).unwrap();
    assert_eq!(limit.model, "MODEL_SWE_1_6_FAST");
    assert_eq!(limit.encode_to_vec(), rate);
    let req = StreamRequest::decode(STREAM).unwrap();
    assert_eq!(req.metadata, limit.metadata);
    assert_eq!(req.metadata.flags, [0, 1]);
    assert_eq!(req.messages[1].content, "查找🐈".repeat(20));
    assert_eq!(
        req.messages[2].call.as_ref().unwrap().name,
        "restricted_exec"
    );
    assert_eq!(req.messages[3].reference.as_deref(), Some("id"));
    assert_eq!(req.encode_to_vec(), STREAM);
}
#[test]
fn node_frames() {
    assert_eq!(encode(STREAM, 0).unwrap(), PLAIN);
    let mut buf = BytesMut::new();
    for &byte in &GZIP[..GZIP.len() - 1] {
        buf.extend_from_slice(&[byte]);
        assert!(decode(&mut buf).unwrap().is_none());
    }
    buf.extend_from_slice(&GZIP[GZIP.len() - 1..]);
    buf.extend_from_slice(PLAIN);
    for flag in [1, 0] {
        assert_eq!(decode(&mut buf).unwrap().unwrap(), (flag, STREAM.to_vec()));
    }
    assert!(buf.is_empty());
}
#[test]
fn flags_and_lengths() {
    for flag in [0, 1, 2, 3, 128] {
        let frame = encode(b"{}", flag).unwrap();
        assert_eq!(frame[0], flag);
        assert_eq!(&frame[1..5], &((frame.len() - 5) as u32).to_be_bytes());
        assert_eq!(
            decode(&mut BytesMut::from(&frame[..])).unwrap().unwrap(),
            (flag, b"{}".to_vec())
        );
    }
}
#[test]
fn malformed() {
    for bad in [
        &[4, 0, 0, 0, 0][..],
        &[0, 255, 255, 255, 255],
        &[1, 0, 0, 0, 1, 0],
    ] {
        assert!(decode(&mut BytesMut::from(bad)).is_err());
    }
}
#[test]
#[ignore = "export for offline Node verification"]
fn export_rust_frame() {
    std::fs::write("target/rust-frame.bin", encode(STREAM, 1).unwrap()).unwrap();
}
