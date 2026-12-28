//! `TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256`, the one suite SHIP §9.1 makes mandatory.
//!
//! `rustls` ships no CBC suite and lets a provider bring its own record protection, so
//! this is that and nothing more: the key exchange, the signatures and the PRF are the
//! provider's, and the block cipher and hash are RustCrypto's.
//!
//! CBC in TLS 1.2 is MAC-then-encrypt, whose history is padding oracles: a receiver that
//! takes measurably longer over one kind of bad record than another decrypts for whoever
//! is timing it (Lucky Thirteen, <https://www.isg.rhul.ac.uk/tls/Lucky13.html>). So the
//! padding length is a secret here until the MAC has been checked. Every byte that could
//! be padding, every block that could be the MAC's last and every place the MAC could
//! start is visited for every record, and there is one error for every failure.

use alloc::boxed::Box;

use aes::Aes128;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use hmac::{Hmac, KeyInit, Mac};
use rustls::crypto::SecureRandom;
use rustls::crypto::cipher::{
    AeadKey, InboundOpaqueMessage, InboundPlainMessage, KeyBlockShape, MessageDecrypter,
    MessageEncrypter, OutboundOpaqueMessage, OutboundPlainMessage, PrefixedPayload,
    Tls12AeadAlgorithm, UnsupportedOperationError,
};
use rustls::{ConnectionTrafficSecrets, ContentType, Error, ProtocolVersion};
use sha2::Sha256;
use subtle::{Choice, ConditionallySelectable, ConstantTimeEq, ConstantTimeLess};

const BLOCK: usize = 16;
const MAC: usize = 32;
const HASH_BLOCK: usize = 64;
/// `seq_num || type || version || length`, which the MAC covers ahead of the content.
const HEADER: usize = 13;
/// The most padding a record can end with, its length byte included.
const MAX_PADDING: usize = 256;
/// The largest TLSCompressed fragment (RFC 5246 §6.2.1).
const MAX_CONTENT: usize = 1 << 14;

/// AES-128-CBC with HMAC-SHA256 (RFC 5246 §6.2.3.2), drawing its IVs from `random`.
pub(crate) struct Aes128CbcSha256 {
    pub(crate) random: &'static dyn SecureRandom,
}

impl Tls12AeadAlgorithm for Aes128CbcSha256 {
    /// `rustls` cuts the key block into two keys and then two IVs. This suite's key block
    /// (RFC 5246 §6.3) is two MAC keys and then two cipher keys, and TLS 1.2 derives no IV
    /// for CBC, so the MAC key travels as the key and the cipher key as the IV.
    fn key_block_shape(&self) -> KeyBlockShape {
        KeyBlockShape {
            enc_key_len: MAC,
            fixed_iv_len: BLOCK,
            explicit_nonce_len: 0,
        }
    }

    fn encrypter(&self, mac_key: AeadKey, key: &[u8], _: &[u8]) -> Box<dyn MessageEncrypter> {
        Box::new(Encrypter {
            mac_key: hmac_key(mac_key.as_ref()),
            key: cipher_key(key),
            random: self.random,
        })
    }

    fn decrypter(&self, mac_key: AeadKey, key: &[u8]) -> Box<dyn MessageDecrypter> {
        Box::new(Decrypter {
            mac: SecretLengthHmac::new(mac_key.as_ref()),
            key: cipher_key(key),
        })
    }

    fn extract_keys(
        &self,
        _: AeadKey,
        _: &[u8],
        _: &[u8],
    ) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Err(UnsupportedOperationError)
    }
}

fn hmac_key(key: &[u8]) -> Hmac<Sha256> {
    Hmac::new_from_slice(key).expect("HMAC takes a key of any length")
}

fn cipher_key(key: &[u8]) -> [u8; BLOCK] {
    key.try_into()
        .expect("rustls cuts it to `KeyBlockShape::fixed_iv_len`")
}

fn mac_header(seq: u64, typ: ContentType, length: usize) -> [u8; HEADER] {
    let mut header = [0; HEADER];
    header[..8].copy_from_slice(&seq.to_be_bytes());
    header[8] = typ.into();
    header[9..11].copy_from_slice(&u16::from(ProtocolVersion::TLSv1_2).to_be_bytes());
    header[11..].copy_from_slice(&(length as u16).to_be_bytes());
    header
}

struct Encrypter {
    mac_key: Hmac<Sha256>,
    key: [u8; BLOCK],
    random: &'static dyn SecureRandom,
}

impl MessageEncrypter for Encrypter {
    fn encrypt(
        &mut self,
        msg: OutboundPlainMessage<'_>,
        seq: u64,
    ) -> Result<OutboundOpaqueMessage, Error> {
        let content = msg.payload.len();
        let mut iv = [0; BLOCK];
        self.random.fill(&mut iv)?;

        let mut payload = PrefixedPayload::with_capacity(self.encrypted_payload_len(content));
        payload.extend_from_slice(&iv);
        payload.extend_from_chunks(&msg.payload);

        let mut mac = self.mac_key.clone();
        mac.update(&mac_header(seq, msg.typ, content));
        mac.update(&payload.as_ref()[BLOCK..]);
        payload.extend_from_slice(&mac.finalize().into_bytes());

        // One to sixteen bytes, each saying how many follow it.
        let padding = BLOCK - (content + MAC) % BLOCK;
        payload.extend_from_slice(&[(padding - 1) as u8; BLOCK][..padding]);

        let mut cipher = cbc::Encryptor::<Aes128>::new(&self.key.into(), &iv.into());
        for block in payload.as_mut()[BLOCK..].as_chunks_mut::<BLOCK>().0 {
            cipher.encrypt_block(block.into());
        }
        Ok(OutboundOpaqueMessage::new(msg.typ, msg.version, payload))
    }

    fn encrypted_payload_len(&self, payload_len: usize) -> usize {
        BLOCK + (payload_len + MAC) / BLOCK * BLOCK + BLOCK
    }
}

struct Decrypter {
    mac: SecretLengthHmac,
    key: [u8; BLOCK],
}

impl MessageDecrypter for Decrypter {
    fn decrypt<'a>(
        &mut self,
        mut msg: InboundOpaqueMessage<'a>,
        seq: u64,
    ) -> Result<InboundPlainMessage<'a>, Error> {
        let record = &mut msg.payload;
        // Public facts: how long the record is, not how long its content is.
        if !record.len().is_multiple_of(BLOCK)
            || record.len() < BLOCK + (MAC + 1).next_multiple_of(BLOCK)
        {
            return Err(Error::DecryptError);
        }
        let (iv, body) = record
            .split_first_chunk_mut::<BLOCK>()
            .expect("checked above");
        let mut cipher = cbc::Decryptor::<Aes128>::new(&self.key.into(), (&*iv).into());
        for block in body.as_chunks_mut::<BLOCK>().0 {
            cipher.decrypt_block(block.into());
        }

        let (content, valid) = self.authenticate(body, seq, msg.typ);
        if !bool::from(valid) {
            return Err(Error::DecryptError);
        }
        if content > MAX_CONTENT {
            return Err(Error::PeerSentOversizedRecord);
        }
        Ok(msg.into_plain_message_range(BLOCK..BLOCK + content))
    }
}

impl Decrypter {
    /// How much of a decrypted `content || MAC || padding` is content, and whether both the
    /// padding and the MAC are right. The length means nothing unless they are, and the
    /// time taken depends on `body.len()` only.
    fn authenticate(&self, body: &[u8], seq: u64, typ: ContentType) -> (usize, Choice) {
        let most = body.len() - MAC - 1;
        let claimed = u64::from(body[body.len() - 1]);

        let mut valid = !(most as u64).ct_lt(&claimed);
        for (back, byte) in body.iter().rev().take(MAX_PADDING).enumerate() {
            let is_padding = !claimed.ct_lt(&(back as u64));
            valid &= !is_padding | u64::from(*byte).ct_eq(&claimed);
        }
        // A record with bad padding is checked as if it had none (RFC 5246 §6.2.3.2).
        let padding = u64::conditional_select(&0, &claimed, valid);
        let content = most - padding as usize;

        // The MAC, gathered from wherever it starts without indexing by where that is.
        let mut sent = [0u8; MAC];
        let first = most.saturating_sub(MAX_PADDING - 1);
        for start in first..=most {
            let here = (start as u64).ct_eq(&(content as u64));
            for (byte, candidate) in sent.iter_mut().zip(&body[start..start + MAC]) {
                byte.conditional_assign(candidate, here);
            }
        }

        let expected = self
            .mac
            .of(&mac_header(seq, typ, content), body, content, most);
        valid &= expected.ct_eq(&sent);
        (content, valid)
    }
}

/// HMAC-SHA256 over a message whose length must not show in the time taken.
struct SecretLengthHmac {
    inner: [u32; 8],
    outer: [u32; 8],
}

impl SecretLengthHmac {
    fn new(key: &[u8]) -> Self {
        let keyed = |pad: u8| {
            let mut block = [pad; HASH_BLOCK];
            for (byte, key) in block.iter_mut().zip(key) {
                *byte ^= key;
            }
            let mut state = SHA256_INITIAL;
            compress(&mut state, &block);
            state
        };
        Self {
            inner: keyed(0x36),
            outer: keyed(0x5c),
        }
    }

    /// The MAC of `header || body[..length]`, where `length` is secret and at most `most`.
    fn of(&self, header: &[u8; HEADER], body: &[u8], length: usize, most: usize) -> [u8; MAC] {
        let end = (HEADER + length) as u64;
        let bits = ((HASH_BLOCK as u64 + end) * 8).to_be_bytes();
        // SHA-256 appends a one bit and an eight-byte length.
        let last = (end + 8) / HASH_BLOCK as u64;
        let blocks = (HEADER + most + 8) / HASH_BLOCK + 1;

        let mut state = self.inner;
        let mut digest = [0u32; 8];
        for index in 0..blocks {
            let is_last = (index as u64).ct_eq(&last);
            let mut block = [0u8; HASH_BLOCK];
            for (offset, byte) in block.iter_mut().enumerate() {
                let position = index * HASH_BLOCK + offset;
                let message = match position.checked_sub(HEADER) {
                    None => header[position],
                    Some(at) => body.get(at).copied().unwrap_or(0),
                };
                let position = position as u64;
                byte.conditional_assign(&message, position.ct_lt(&end));
                byte.conditional_assign(&0x80, position.ct_eq(&end));
                if let Some(at) = offset.checked_sub(HASH_BLOCK - 8) {
                    byte.conditional_assign(&bits[at], is_last);
                }
            }
            compress(&mut state, &block);
            for (word, candidate) in digest.iter_mut().zip(&state) {
                word.conditional_assign(candidate, is_last);
            }
        }

        let mut block = [0u8; HASH_BLOCK];
        block[..MAC].copy_from_slice(&bytes_of(&digest));
        block[MAC] = 0x80;
        block[HASH_BLOCK - 8..].copy_from_slice(&(((HASH_BLOCK + MAC) * 8) as u64).to_be_bytes());
        let mut state = self.outer;
        compress(&mut state, &block);
        bytes_of(&state)
    }
}

/// FIPS 180-4 §5.3.3.
const SHA256_INITIAL: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

fn compress(state: &mut [u32; 8], block: &[u8; HASH_BLOCK]) {
    sha2::block_api::compress256(state, core::slice::from_ref(block));
}

fn bytes_of(state: &[u32; 8]) -> [u8; MAC] {
    let mut bytes = [0; MAC];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *chunk = word.to_be_bytes();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Every content length against every padding length that can follow it, compared with
    /// the ordinary HMAC over the same bytes.
    #[test]
    fn the_secret_length_hmac_is_hmac() {
        let key = [7u8; MAC];
        let secret = SecretLengthHmac::new(&key);
        let body: Vec<u8> = (0..400u32).map(|i| (i * 31) as u8).collect();
        for most in [0usize, 1, 42, 43, 50, 51, 52, 114, 115, 116, 300] {
            for length in most.saturating_sub(MAX_PADDING)..=most {
                let header = mac_header(3, ContentType::ApplicationData, length);
                let mut plain = hmac_key(&key);
                plain.update(&header);
                plain.update(&body[..length]);
                assert_eq!(
                    secret.of(&header, &body, length, most),
                    <[u8; MAC]>::from(plain.finalize().into_bytes()),
                    "{length} of at most {most}"
                );
            }
        }
    }

    /// `content || MAC || padding`, with `padding + 1` padding bytes.
    fn body(content: &[u8], padding: u8) -> Vec<u8> {
        let mut mac = hmac_key(&[7; MAC]);
        mac.update(&mac_header(1, ContentType::ApplicationData, content.len()));
        mac.update(content);
        let mut body = content.to_vec();
        body.extend_from_slice(&mac.finalize().into_bytes());
        body.extend(core::iter::repeat_n(padding, usize::from(padding) + 1));
        body
    }

    fn authenticate(body: &[u8]) -> Option<usize> {
        let decrypter = Decrypter {
            mac: SecretLengthHmac::new(&[7; MAC]),
            key: [0; BLOCK],
        };
        let (content, valid) = decrypter.authenticate(body, 1, ContentType::ApplicationData);
        bool::from(valid).then_some(content)
    }

    /// A sender may pad by up to 256 bytes (RFC 5246 §6.2.3.2).
    #[test]
    fn every_permitted_padding_is_accepted() {
        for length in [0, 1, 40, 300] {
            let content = alloc::vec![0xAB; length];
            for padding in 0..=255 {
                assert_eq!(authenticate(&body(&content, padding)), Some(length));
            }
        }
    }

    #[test]
    fn a_change_to_any_byte_is_refused() {
        // 029-audit-hardening/SR-024, 031-list-writes/SR-022
        for (length, padding) in [(0, 15), (5, 10), (60, 3), (20, 255)] {
            let good = body(&alloc::vec![0x5A; length], padding);
            assert!(authenticate(&good).is_some());
            for at in 0..good.len() {
                for change in [0x01, 0x80, 0xFF] {
                    let mut bad = good.clone();
                    bad[at] ^= change;
                    assert_eq!(authenticate(&bad), None, "byte {at} ^ {change:#x}");
                }
            }
        }
    }
}
