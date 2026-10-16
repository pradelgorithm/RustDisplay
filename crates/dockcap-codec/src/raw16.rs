//! Raw 16-bit memory-write encoding recovered at ARM64 VA 0x100296114.
//!
//! The compressed encoder at 0x10026285c also uses this as a fallback. Its
//! connection to DL3 atoms and applicability to a particular dock are unresolved.
//! Pixel channel layout is not inferred: callers supply already-encoded u16 words.

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("raw16 write at {address:#x} with {pixels} pixels exceeds the 24-bit address space")]
    AddressRange { address: u32, pixels: usize },
    #[error("raw16 encoded length overflow")]
    LengthOverflow,
    #[error("cannot allocate raw16 command buffer: {0}")]
    Allocation(#[from] std::collections::TryReserveError),
}

/// Encodes `AF 68 address24BE count8 pixel16BE...` in chunks of up to 256 pixels.
/// A count byte of zero means 256, not an empty write. No device I/O is performed.
pub fn encode(address: u32, pixels: &[u16]) -> Result<Vec<u8>, Error> {
    const ADDRESS_SPACE: usize = 1 << 24;
    let pixel_bytes = pixels.len().checked_mul(2).ok_or(Error::LengthOverflow)?;
    if address as usize >= ADDRESS_SPACE || pixel_bytes > ADDRESS_SPACE - address as usize {
        return Err(Error::AddressRange {
            address,
            pixels: pixels.len(),
        });
    }
    let blocks = pixels.len() / 256 + usize::from(pixels.len() % 256 != 0);
    let encoded_bytes = blocks
        .checked_mul(6)
        .and_then(|headers| headers.checked_add(pixel_bytes))
        .ok_or(Error::LengthOverflow)?;
    let mut out = Vec::new();
    out.try_reserve_exact(encoded_bytes)?;
    let mut position = address;
    for block in pixels.chunks(256) {
        let addr = position.to_be_bytes();
        out.extend_from_slice(&[0xaf, 0x68, addr[1], addr[2], addr[3], block.len() as u8]);
        for pixel in block {
            out.extend_from_slice(&pixel.to_be_bytes());
        }
        position += block.len() as u32 * 2;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_scalar_layout_uses_big_endian_address_and_pixel_words() {
        assert_eq!(
            encode(0x123456, &[0x0102, 0xa0b0]).unwrap(),
            [0xaf, 0x68, 0x12, 0x34, 0x56, 2, 1, 2, 0xa0, 0xb0]
        );
        assert!(encode(0, &[]).unwrap().is_empty());
    }

    #[test]
    fn zero_count_encodes_256_and_next_block_advances_by_pixel_bytes() {
        let pixels = [0x1234; 257];
        let out = encode(0x102030, &pixels).unwrap();
        assert_eq!(out.len(), 514 + 12);
        assert_eq!(&out[..6], &[0xaf, 0x68, 0x10, 0x20, 0x30, 0]);
        assert_eq!(&out[518..], &[0xaf, 0x68, 0x10, 0x22, 0x30, 1, 0x12, 0x34]);
    }

    #[test]
    fn validates_address_space_before_allocation_and_does_not_wrap() {
        assert!(encode(0xfffffe, &[0xffff]).is_ok());
        assert!(matches!(
            encode(0xffffff, &[0]),
            Err(Error::AddressRange { .. })
        ));
        assert!(matches!(
            encode(0x1000000, &[]),
            Err(Error::AddressRange { .. })
        ));
    }
}
