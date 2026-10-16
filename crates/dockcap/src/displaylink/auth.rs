//! HDCP-derived session authentication used by the DL3 control transport.
//! Wire constants are protocol facts from the pinned Vino v3 publication.
//! Secret material is ephemeral, zeroized on drop, and deliberately has no Debug.

use aes::{
    cipher::{BlockEncrypt, KeyInit},
    Aes128,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

#[derive(Debug, thiserror::Error)]
pub enum CipherError {
    #[error("traffic cipher counter would wrap")]
    Counter,
    #[error("traffic plaintext length {0} exceeds the control envelope capacity")]
    Length(usize),
}

/// Shared CTR construction for the control and video configuration channels.
pub(crate) fn crypt(
    key: &[u8; 16],
    nonce: &[u8; 8],
    sequence: u32,
    content: &[u8],
) -> Result<Vec<u8>, CipherError> {
    if content.len() > 65507 {
        return Err(CipherError::Length(content.len()));
    }
    let count = content.len().div_ceil(16) as u32;
    sequence.checked_add(count).ok_or(CipherError::Counter)?;
    let mut output = Vec::with_capacity(content.len());
    for (index, chunk) in content.chunks(16).enumerate() {
        let mut input = [0; 16];
        input[..8].copy_from_slice(nonce);
        input[12..].copy_from_slice(&(sequence + index as u32).to_be_bytes());
        let stream = Zeroizing::new(block(key, &input));
        output.extend(chunk.iter().zip(stream.iter()).map(|(p, k)| p ^ k));
    }
    Ok(output)
}

pub(crate) fn traffic_tag(
    key: &[u8; 16],
    nonce: &[u8; 8],
    sequence: u32,
    ciphertext: &[u8],
) -> [u8; 16] {
    let mut domain = *nonce;
    domain[0] ^= 0x80;
    let mut state = <cmac::Cmac<Aes128> as Mac>::new_from_slice(key).unwrap();
    state.update(&domain);
    state.update(&u64::from(sequence).to_be_bytes());
    state.update(ciphertext);
    state.finalize().into_bytes().into()
}

/// Convert the delivered session key into DisplayLink's traffic key. This is a
/// protocol constant shared by the control and per-head video channels.
pub(crate) fn traffic_key(key: &mut [u8; 16]) {
    const MASK: [u8; 16] = [
        0x26, 0xab, 0xee, 0x38, 0x93, 0xd0, 0xc4, 0x32, 0x61, 0x43, 0xa4, 0xbf, 0x5b, 0x45, 0xd6,
        0xec,
    ];
    for (byte, mask) in key.iter_mut().zip(MASK) {
        *byte ^= mask;
    }
}

pub(crate) fn block(key: &[u8; 16], value: &[u8; 16]) -> [u8; 16] {
    let cipher = Aes128::new_from_slice(key).unwrap();
    let mut output = (*value).into();
    cipher.encrypt_block(&mut output);
    output.into()
}

pub(crate) fn mac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut state = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap();
    state.update(data);
    state.finalize().into_bytes().into()
}

fn derive(
    km: &[u8; 16],
    tx: &[u8; 8],
    rx: &[u8; 8],
    locality: &[u8; 8],
    counter: u8,
) -> Zeroizing<[u8; 16]> {
    let mut key = Zeroizing::new(*km);
    for (k, n) in key[8..].iter_mut().zip(locality) {
        *k ^= n;
    }
    let mut input = [0; 16];
    input[..8].copy_from_slice(tx);
    input[8..].copy_from_slice(rx);
    input[15] ^= counter;
    Zeroizing::new(block(&key, &input))
}

pub(crate) fn derived_key(km: &[u8; 16], tx: &[u8; 8], rx: &[u8; 8]) -> Zeroizing<[u8; 32]> {
    let first = derive(km, tx, rx, &[0; 8], 0);
    let second = derive(km, tx, rx, &[0; 8], 1);
    let mut key = Zeroizing::new([0; 32]);
    key[..16].copy_from_slice(first.as_ref());
    key[16..].copy_from_slice(second.as_ref());
    key
}

pub(crate) fn h_prime(kd: &[u8; 32], tx: &[u8; 8], repeater: bool) -> [u8; 32] {
    let mut input = *tx;
    input[7] ^= u8::from(repeater);
    mac(kd, &input)
}

pub(crate) fn l_prime(kd: &[u8; 32], rx: &[u8; 8], locality: &[u8; 8]) -> [u8; 32] {
    let mut key = Zeroizing::new(*kd);
    for (k, r) in key[24..].iter_mut().zip(rx) {
        *k ^= r;
    }
    mac(key.as_ref(), locality)
}

pub(crate) fn wrap_session_key(
    km: &[u8; 16],
    tx: &[u8; 8],
    rx: &[u8; 8],
    locality: &[u8; 8],
    session_key: &[u8; 16],
) -> [u8; 16] {
    let mask = derive(km, tx, rx, locality, 2);
    let mut output = *session_key;
    for (out, mask) in output.iter_mut().zip(mask.iter()) {
        *out ^= mask;
    }
    for (out, r) in output[8..].iter_mut().zip(rx) {
        *out ^= r;
    }
    output
}

/// DisplayLink's outgoing authentication wrapper, separate from the HDCP payload.
pub(crate) fn message(
    counter: u32,
    id: u8,
    payload: &[u8],
    body_length: usize,
    inner_length: u16,
    auxiliary: u16,
) -> Vec<u8> {
    assert!(payload.len() <= body_length - 28);
    let mut body = vec![0; body_length];
    body[..2].copy_from_slice(&inner_length.to_le_bytes());
    body[2] = 0x10;
    body[4..8].copy_from_slice(&counter.to_le_bytes());
    body[22] = 0x30;
    body[27] = id;
    body[28..28 + payload.len()].copy_from_slice(payload);
    super::wire::encode(4, 4, auxiliary, 0, &body).unwrap()
}

pub(crate) fn initial_ack() -> Vec<u8> {
    let mut body = [0; 32];
    body[0] = 0x14;
    body[2] = 0x76;
    body[4] = 1;
    super::wire::encode(4, 4, 10, 0, &body).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aes_matches_fips197_known_answer() {
        let key = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let input = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        assert_eq!(
            block(&key, &input),
            [
                0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
                0xc5, 0x5a
            ]
        );
    }
    #[test]
    fn hmac_matches_rfc4231_case1() {
        assert_eq!(
            mac(&[0x0b; 20], b"Hi There"),
            [
                0xb0, 0x34, 0x4c, 0x61, 0xd8, 0xdb, 0x38, 0x53, 0x5c, 0xa8, 0xaf, 0xce, 0xaf, 0x0b,
                0xf1, 0x2b, 0x88, 0x1d, 0xc2, 0x00, 0xc9, 0x83, 0x3d, 0xa7, 0x26, 0xe9, 0x37, 0x6c,
                0x2e, 0x32, 0xcf, 0xf7
            ]
        );
    }
}
