use bytes::{Buf, BytesMut};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use std::io::{Read, Write};

const LIMIT: usize = 16 * 1024 * 1024;
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("unsupported frame flags {0:#x}")]
    Flags(u8),
    #[error("frame exceeds 16 MiB")]
    Size,
    #[error("invalid gzip: {0}")]
    Gzip(#[from] std::io::Error),
}

fn check(flags: u8, size: usize) -> Result<(), FrameError> {
    if !matches!(flags, 0..=3 | 128) {
        return Err(FrameError::Flags(flags));
    }
    if size > LIMIT {
        return Err(FrameError::Size);
    }
    Ok(())
}

/// Connect uses bit 0 for gzip and bit 1 for EndStream.
/// Binary gRPC-Web trailers use 0x80.
pub fn encode(data: &[u8], flags: u8) -> Result<Vec<u8>, FrameError> {
    check(flags, data.len())?;
    let mut frame = vec![flags, 0, 0, 0, 0];
    if flags & 1 != 0 {
        let mut gzip = GzEncoder::new(frame, Compression::default());
        gzip.write_all(data)?;
        frame = gzip.finish()?;
    } else {
        frame.extend_from_slice(data);
    }
    let len = frame.len() - 5;
    check(flags, len)?;
    frame[1..5].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(frame)
}

/// Incomplete frames remain buffered for the next chunk.
pub fn decode(buf: &mut BytesMut) -> Result<Option<(u8, Vec<u8>)>, FrameError> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let flags = buf[0];
    let len = (&buf[1..5]).get_u32() as usize;
    check(flags, len)?;
    if buf.len() < 5 + len {
        return Ok(None);
    }
    let payload = &buf[5..5 + len];
    let data = if flags & 1 != 0 {
        let mut out = Vec::new();
        MultiGzDecoder::new(payload)
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut out)?;
        check(flags, out.len())?;
        out
    } else {
        payload.to_vec()
    };
    buf.advance(5 + len);
    Ok(Some((flags, data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_payload_is_not_consumed() {
        let mut b = BytesMut::from(&[0, 0, 0, 0, 2, 1][..]);
        let original = b.clone();
        assert!(decode(&mut b).unwrap().is_none());
        assert_eq!(b, original);
    }

    #[test]
    fn rejects_inflated_payload_over_limit() {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(&vec![0; LIMIT + 1]).unwrap();
        let mut frame = encode(&gzip.finish().unwrap(), 0).unwrap();
        frame[0] = 1;
        assert!(matches!(
            decode(&mut BytesMut::from(&frame[..])),
            Err(FrameError::Size)
        ));
    }
}
