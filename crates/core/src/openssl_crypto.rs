//! OpenSSL-backed `rustls` crypto provider with multipath QUIC packet-key support.
//!
//! `rustls-openssl 0.4.2` does not override `rustls::quic::PacketKey::{encrypt,decrypt}_in_place_for_path`,
//! whose default implementations return `Err(EncryptError)` / `Err(DecryptError)`. Because
//! `noq-proto 1.7.0` always calls the `*_for_path` methods (even for single-path `path_id = 0`),
//! we wrap the TLS 1.3 suites' `quic::Algorithm` to derive per-path nonces via `Nonce::for_path`
//! while delegating all other crypto and header protection to `rustls-openssl`.

use openssl::cipher::{Cipher, CipherRef};
use openssl::cipher_ctx::CipherCtx;
use rustls::crypto::{CipherSuiteCommon, CryptoProvider};
use rustls::crypto::cipher::{AeadKey, Iv, Nonce};
use rustls::{CipherSuite, Error, SupportedCipherSuite, Tls13CipherSuite, quic};
use std::sync::{Arc, OnceLock};

const TAG_LEN: usize = 16;

#[derive(Debug, Clone, Copy)]
enum QuicAead {
    Aes128Gcm,
    Aes256Gcm,
    ChaCha20Poly1305,
}

impl QuicAead {
    fn from_suite(suite: CipherSuite) -> Option<Self> {
        match suite {
            CipherSuite::TLS13_AES_128_GCM_SHA256 => Some(Self::Aes128Gcm),
            CipherSuite::TLS13_AES_256_GCM_SHA384 => Some(Self::Aes256Gcm),
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => Some(Self::ChaCha20Poly1305),
            _ => None,
        }
    }

    fn cipher(self) -> &'static CipherRef {
        match self {
            Self::Aes128Gcm => Cipher::aes_128_gcm(),
            Self::Aes256Gcm => Cipher::aes_256_gcm(),
            Self::ChaCha20Poly1305 => Cipher::chacha20_poly1305(),
        }
    }

    fn limits(self) -> (u64, u64) {
        match self {
            Self::Aes128Gcm | Self::Aes256Gcm => (1 << 23, 1 << 52),
            Self::ChaCha20Poly1305 => (u64::MAX, 1 << 36),
        }
    }
}

struct MultipathQuicAlg {
    inner: &'static dyn quic::Algorithm,
    aead: QuicAead,
}

impl quic::Algorithm for MultipathQuicAlg {
    fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn quic::PacketKey> {
        let (confidentiality_limit, integrity_limit) = self.aead.limits();
        Box::new(MultipathPacketKey {
            aead: self.aead,
            key,
            iv,
            confidentiality_limit,
            integrity_limit,
        })
    }

    fn header_protection_key(&self, key: AeadKey) -> Box<dyn quic::HeaderProtectionKey> {
        self.inner.header_protection_key(key)
    }

    fn aead_key_len(&self) -> usize {
        self.inner.aead_key_len()
    }

    fn fips(&self) -> bool {
        self.inner.fips()
    }
}

struct MultipathPacketKey {
    aead: QuicAead,
    key: AeadKey,
    iv: Iv,
    confidentiality_limit: u64,
    integrity_limit: u64,
}

impl MultipathPacketKey {
    fn encrypt_with_nonce(
        &self,
        nonce: &[u8; 12],
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<quic::Tag, Error> {
        let cipher = self.aead.cipher();
        let mut ctx = CipherCtx::new().map_err(|_| Error::EncryptError)?;
        ctx.encrypt_init(Some(cipher), Some(self.key.as_ref()), Some(nonce))
            .map_err(|_| Error::EncryptError)?;
        ctx.cipher_update(header, None)
            .map_err(|_| Error::EncryptError)?;
        let count = ctx
            .cipher_update_inplace(payload, payload.len())
            .map_err(|_| Error::EncryptError)?;
        debug_assert_eq!(count, payload.len());
        let rest = ctx.cipher_final(&mut []).map_err(|_| Error::EncryptError)?;
        debug_assert_eq!(rest, 0);
        let mut tag = [0u8; TAG_LEN];
        ctx.tag(&mut tag).map_err(|_| Error::EncryptError)?;
        Ok(quic::Tag::from(tag.as_ref()))
    }

    fn decrypt_with_nonce<'a>(
        &self,
        nonce: &[u8; 12],
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let payload_len = payload.len();
        if payload_len < TAG_LEN {
            return Err(Error::DecryptError);
        }
        let (ciphertext, tag) = payload.split_at_mut(payload_len - TAG_LEN);
        let cipher = self.aead.cipher();
        let mut ctx = CipherCtx::new().map_err(|_| Error::DecryptError)?;
        ctx.decrypt_init(Some(cipher), Some(self.key.as_ref()), Some(nonce))
            .map_err(|_| Error::DecryptError)?;
        ctx.cipher_update(header, None)
            .map_err(|_| Error::DecryptError)?;
        ctx.set_tag(tag).map_err(|_| Error::DecryptError)?;
        let count = ctx
            .cipher_update_inplace(ciphertext, ciphertext.len())
            .map_err(|_| Error::DecryptError)?;
        debug_assert_eq!(count, ciphertext.len());
        let rest = ctx.cipher_final(&mut []).map_err(|_| Error::DecryptError)?;
        debug_assert_eq!(rest, 0);
        Ok(&payload[..count + rest])
    }
}

impl quic::PacketKey for MultipathPacketKey {
    fn encrypt_in_place(
        &self,
        packet_number: u64,
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<quic::Tag, Error> {
        let nonce = Nonce::new(&self.iv, packet_number).0;
        self.encrypt_with_nonce(&nonce, header, payload)
    }

    fn encrypt_in_place_for_path(
        &self,
        path_id: u32,
        packet_number: u64,
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<quic::Tag, Error> {
        let nonce = Nonce::for_path(path_id, &self.iv, packet_number).0;
        self.encrypt_with_nonce(&nonce, header, payload)
    }

    fn decrypt_in_place<'a>(
        &self,
        packet_number: u64,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let nonce = Nonce::new(&self.iv, packet_number).0;
        self.decrypt_with_nonce(&nonce, header, payload)
    }

    fn decrypt_in_place_for_path<'a>(
        &self,
        path_id: u32,
        packet_number: u64,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        let nonce = Nonce::for_path(path_id, &self.iv, packet_number).0;
        self.decrypt_with_nonce(&nonce, header, payload)
    }

    fn tag_len(&self) -> usize {
        TAG_LEN
    }

    fn confidentiality_limit(&self) -> u64 {
        self.confidentiality_limit
    }

    fn integrity_limit(&self) -> u64 {
        self.integrity_limit
    }
}

fn wrap_cipher_suites(suites: Vec<SupportedCipherSuite>) -> Vec<SupportedCipherSuite> {
    static WRAPPED: OnceLock<Vec<SupportedCipherSuite>> = OnceLock::new();
    WRAPPED
        .get_or_init(|| {
            let mut out: Vec<SupportedCipherSuite> = suites
                .into_iter()
                .map(|suite| {
                    let SupportedCipherSuite::Tls13(inner) = suite else {
                        return suite;
                    };
                    let (Some(inner_quic), Some(aead)) =
                        (inner.quic, QuicAead::from_suite(inner.common.suite))
                    else {
                        return suite;
                    };
                    let wrapped_quic: &'static dyn quic::Algorithm = Box::leak(Box::new(
                        MultipathQuicAlg {
                            inner: inner_quic,
                            aead,
                        },
                    ));
                    let wrapped_suite: &'static Tls13CipherSuite =
                        Box::leak(Box::new(Tls13CipherSuite {
                            common: CipherSuiteCommon {
                                suite: inner.common.suite,
                                hash_provider: inner.common.hash_provider,
                                confidentiality_limit: inner.common.confidentiality_limit,
                            },
                            hkdf_provider: inner.hkdf_provider,
                            aead_alg: inner.aead_alg,
                            quic: Some(wrapped_quic),
                        }));
                    SupportedCipherSuite::Tls13(wrapped_suite)
                })
                .collect();
            // Prefer ChaCha20-Poly1305 for 1-RTT traffic and QUIC retry tokens on CPUs without
            // AES-NI/SSE2, while keeping TLS13_AES_128_GCM_SHA256 for QUIC Initial packets (RFC 9001).
            out.sort_by_key(|suite| match suite.suite() {
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => 0,
                CipherSuite::TLS13_AES_128_GCM_SHA256 => 1,
                CipherSuite::TLS13_AES_256_GCM_SHA384 => 2,
                _ => 3,
            });
            out
        })
        .clone()
}

pub(crate) fn openssl_crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = rustls_openssl::default_provider();
    provider.cipher_suites = wrap_cipher_suites(provider.cipher_suites);
    Arc::new(provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_prefers_chacha_and_keeps_aes128_for_quic_initial() {
        let provider = openssl_crypto_provider();
        assert_eq!(
            provider.cipher_suites[0].suite(),
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
        );
        let aes128 = provider
            .cipher_suites
            .iter()
            .find(|s| s.suite() == CipherSuite::TLS13_AES_128_GCM_SHA256)
            .expect("TLS13_AES_128_GCM_SHA256 must be present for QUIC Initial packets");
        assert!(aes128.tls13().and_then(|s| s.quic).is_some());
    }

    #[test]
    fn multipath_quic_packet_keys_roundtrip_and_bind_path_id() {
        let provider = openssl_crypto_provider();
        let header = b"\x40\x00\x01\x02";
        let plaintext = b"gander multipath quic check";

        for suite_id in [
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            CipherSuite::TLS13_AES_128_GCM_SHA256,
            CipherSuite::TLS13_AES_256_GCM_SHA384,
        ] {
            let suite = provider
                .cipher_suites
                .iter()
                .find(|s| s.suite() == suite_id)
                .and_then(|s| s.tls13())
                .unwrap();
            let quic_alg = suite.quic.unwrap();
            let keys = quic::Keys::initial(
                quic::Version::V1,
                suite,
                quic_alg,
                b"\x01\x02\x03\x04\x05\x06\x07\x08",
                rustls::Side::Client,
            );
            let pkt = keys.local.packet;

            // path_id 0 must match single-path encrypt_in_place bit-for-bit.
            let mut buf_single = plaintext.to_vec();
            let tag_single = pkt.encrypt_in_place(7, header, &mut buf_single).unwrap();
            buf_single.extend_from_slice(tag_single.as_ref());

            let mut buf_p0 = plaintext.to_vec();
            let tag_p0 = pkt
                .encrypt_in_place_for_path(0, 7, header, &mut buf_p0)
                .unwrap();
            buf_p0.extend_from_slice(tag_p0.as_ref());
            assert_eq!(buf_p0, buf_single, "path_id 0 mismatch for {suite_id:?}");

            for path_id in [0u32, 1, 42, u32::MAX] {
                let mut buf = plaintext.to_vec();
                let tag = pkt
                    .encrypt_in_place_for_path(path_id, 9, header, &mut buf)
                    .unwrap();
                buf.extend_from_slice(tag.as_ref());

                if path_id != 0 {
                    assert_ne!(buf, buf_p0, "ciphertext must depend on path_id");
                }

                // Wrong path_id must fail authentication.
                let mut wrong = buf.clone();
                assert!(
                    pkt.decrypt_in_place_for_path(path_id.wrapping_add(1), 9, header, &mut wrong)
                        .is_err(),
                    "wrong path_id must fail decryption for {suite_id:?}"
                );

                let decrypted = pkt
                    .decrypt_in_place_for_path(path_id, 9, header, &mut buf)
                    .unwrap();
                assert_eq!(decrypted, plaintext);
            }
        }
    }
}
