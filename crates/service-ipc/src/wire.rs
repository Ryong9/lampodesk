use std::io;
use std::num::NonZeroU64;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// All lifecycle frames are fixed size: magic, version, message kind, generation (LE).
const MAGIC: &[u8; 4] = b"LDSH";
const VERSION: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub(super) enum Kind {
    Hello = 1,
    Ready,
    Revoke,
    Released,
}

pub(super) async fn write(
    pipe: &mut (impl AsyncWrite + Unpin),
    kind: Kind,
    generation: NonZeroU64,
) -> io::Result<()> {
    let mut bytes = [0u8; 16];
    bytes[..4].copy_from_slice(MAGIC);
    bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
    bytes[6..8].copy_from_slice(&(kind as u16).to_le_bytes());
    bytes[8..].copy_from_slice(&generation.get().to_le_bytes());
    pipe.write_all(&bytes).await
}

/// Idle is allowed; after the first byte a peer has a bounded time to complete its frame.
pub(super) async fn read(
    pipe: &mut (impl AsyncRead + Unpin),
    expected: Kind,
) -> io::Result<Option<NonZeroU64>> {
    let mut bytes = [0u8; 16];
    if pipe.read(&mut bytes[..1]).await? == 0 {
        return Ok(None);
    }
    tokio::time::timeout(crate::DEADLINE, pipe.read_exact(&mut bytes[1..]))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "incomplete service IPC frame"))??;
    if &bytes[..4] != MAGIC
        || bytes[4..6] != VERSION.to_le_bytes()
        || bytes[6..8] != (expected as u16).to_le_bytes()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected service IPC header",
        ));
    }
    NonZeroU64::new(u64::from_le_bytes(bytes[8..].try_into().unwrap()))
        .map(Some)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "zero service IPC generation"))
}

pub(super) fn same_generation(received: NonZeroU64, current: NonZeroU64) -> io::Result<()> {
    if received != current {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected service IPC generation",
        ));
    }
    Ok(())
}

/// True for an explicit revoke of this generation, false for a disconnect.
pub(super) async fn wait_for_revoke(
    pipe: &mut (impl AsyncRead + Unpin),
    current: NonZeroU64,
) -> io::Result<bool> {
    while let Some(received) = read(pipe, Kind::Revoke).await? {
        if received < current {
            continue;
        }
        same_generation(received, current)?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn partial_invalid_and_out_of_order_frames_are_refused() {
        let generation = NonZeroU64::new(1).unwrap();
        let mut frame = Vec::new();
        write(&mut frame, Kind::Hello, generation).await.unwrap();
        assert_eq!(
            read(&mut frame.as_slice(), Kind::Hello).await.unwrap(),
            Some(generation)
        );
        assert!(read(&mut [].as_slice(), Kind::Hello)
            .await
            .unwrap()
            .is_none());
        for len in 1..frame.len() {
            assert_eq!(
                read(&mut &frame[..len], Kind::Hello)
                    .await
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
        for offset in [0, 4, 6, 8] {
            // magic, version, kind, zero generation
            let mut invalid = frame.clone();
            invalid[offset] = 0;
            assert!(read(&mut invalid.as_slice(), Kind::Hello).await.is_err());
        }
        assert!(read(&mut frame.as_slice(), Kind::Ready).await.is_err());
    }

    #[tokio::test]
    async fn a_stale_revoke_does_not_end_the_current_generation() {
        let old = NonZeroU64::new(2).unwrap();
        let current = NonZeroU64::new(3).unwrap();
        let mut bytes = Vec::new();
        write(&mut bytes, Kind::Revoke, old).await.unwrap();
        assert!(!wait_for_revoke(&mut bytes.as_slice(), current)
            .await
            .unwrap()); // EOF after stale frame
        write(&mut bytes, Kind::Revoke, current).await.unwrap();
        let mut stream = bytes.as_slice();
        assert!(wait_for_revoke(&mut stream, current).await.unwrap());
        assert!(stream.is_empty());
        assert!(same_generation(old, current).is_err()); // a stale acknowledgement cannot match
        assert!(wait_for_revoke(&mut &bytes[16..], old).await.is_err());
    }

    #[tokio::test]
    async fn a_peer_that_stops_partway_through_a_frame_times_out() {
        let (mut writer, mut reader) = tokio::io::duplex(16);
        writer.write_all(&MAGIC[..1]).await.unwrap();
        assert_eq!(
            read(&mut reader, Kind::Hello).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
