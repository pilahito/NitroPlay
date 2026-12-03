//! Criptografia Takion (ECDH secp256k1 + GKCrypt AES-128-CTR y AES-128-GMAC IV 16B).
//! Portado en Rust puro desde `lib/src/ecdh.c` y `lib/src/gkcrypt.c` (AGPL-3.0-only).

use crate::rpcrypt::RpCrypt;
use aes::cipher::{generic_array::typenum::U16, BlockEncrypt, KeyInit};
use aes::Aes128;
use aes_gcm::{AeadInPlace, AesGcm};
use hmac::{Hmac, Mac};
use k256::elliptic_curve::sec1::ToEncodedPoint;
use k256::{ecdh::diffie_hellman, PublicKey, SecretKey};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;
type Aes128GcmIv16 = AesGcm<Aes128, U16>;

pub const BLOCK_SIZE: usize = 16;
pub const GMAC_SIZE: usize = 4;
pub const GMAC_KEY_REFRESH_KEY_POS: u64 = 45_000;
pub const GMAC_KEY_REFRESH_IV_OFFSET: u64 = 44_910;
pub const ECDH_SECRET_SIZE: usize = 32;

/// Estado ECDH secp256k1 para el intercambio `BIG`/`BANG`.
pub struct TakionEcdh {
    secret: SecretKey,
}

impl TakionEcdh {
    pub fn generate() -> Result<Self, String> {
        let mut raw = [0u8; 32];
        loop {
            getrandom::getrandom(&mut raw).map_err(|e| format!("ECDH RNG: {e}"))?;
            if let Ok(secret) = SecretKey::from_slice(&raw) {
                return Ok(Self { secret });
            }
        }
    }

    pub fn from_secret_bytes(raw: &[u8; 32]) -> Result<Self, String> {
        let secret = SecretKey::from_slice(raw).map_err(|e| format!("ECDH clave inválida: {e}"))?;
        Ok(Self { secret })
    }

    /// Devuelve `(pub_key_uncompressed_65B, hmac_sha256_32B)`.
    pub fn local_pub_and_sig(&self, handshake_key: &[u8; 16]) -> Result<(Vec<u8>, [u8; 32]), String> {
        let point = self.secret.public_key().to_encoded_point(false);
        let pub_bytes = point.as_bytes().to_vec();
        let mut mac = <HmacSha256 as Mac>::new_from_slice(handshake_key)
            .map_err(|e| format!("HMAC init: {e}"))?;
        mac.update(&pub_bytes);
        let sig: [u8; 32] = mac.finalize().into_bytes().into();
        Ok((pub_bytes, sig))
    }

    /// Calcula el secreto compartido de 32 bytes a partir de la clave publica remota.
    pub fn derive_secret(&self, remote_pub: &[u8]) -> Result<[u8; ECDH_SECRET_SIZE], String> {
        let pk = PublicKey::from_sec1_bytes(remote_pub)
            .map_err(|e| format!("ECDH clave remota inválida: {e}"))?;
        let shared = diffie_hellman(self.secret.to_nonzero_scalar(), pk.as_affine());
        let mut out = [0u8; ECDH_SECRET_SIZE];
        out.copy_from_slice(shared.raw_secret_bytes());
        Ok(out)
    }
}

/// Suma `v` en little-endian con acarreo sobre 16 bytes (identico a `counter_add` en `gkcrypt.c`).
#[inline]
pub fn counter_add(base: &[u8; BLOCK_SIZE], mut v: u64) -> [u8; BLOCK_SIZE] {
    let mut out = *base;
    let mut i = 0;
    while i < BLOCK_SIZE && v != 0 {
        let sum = (out[i] as u64) + v;
        out[i] = (sum & 0xff) as u8;
        v = sum >> 8;
        i += 1;
    }
    out
}

/// Calcula una clave GMAC rotada usando SHA-256 y XOR de mitades (`chiaki_gkcrypt_gen_gmac_key`).
pub fn gen_gmac_key(index: u64, key_base: &[u8; BLOCK_SIZE], iv: &[u8; BLOCK_SIZE]) -> [u8; BLOCK_SIZE] {
    let mut data = [0u8; 32];
    data[..16].copy_from_slice(key_base);
    let iv_off = counter_add(iv, index.saturating_mul(GMAC_KEY_REFRESH_IV_OFFSET));
    data[16..32].copy_from_slice(&iv_off);
    let digest = Sha256::digest(data);
    let mut out = [0u8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        out[i] = digest[i] ^ digest[i + BLOCK_SIZE];
    }
    out
}

/// Cifra `plain` haciendo XOR contra el flujo de ceros cifrado con `RpCrypt` contador 0 (`LaunchSpec`).
pub fn rpcrypt_keystream_xor_zero(crypt: &RpCrypt, counter: u64, plain: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; plain.len()];
    crypt.encrypt(counter, &mut out);
    for (o, &p) in out.iter_mut().zip(plain.iter()) {
        *o ^= p;
    }
    out
}

/// Cifrador/autenticador Takion (`index=2` local envio, `index=3` remoto recepcion).
#[derive(Clone)]
pub struct GkCrypt {
    pub index: u8,
    aes_ecb: Aes128,
    key_base: [u8; BLOCK_SIZE],
    iv: [u8; BLOCK_SIZE],
    key_gmac_base: [u8; BLOCK_SIZE],
    key_gmac_current: [u8; BLOCK_SIZE],
    key_gmac_index_current: u64,
}

impl GkCrypt {
    pub fn new(index: u8, handshake_key: &[u8; 16], ecdh_secret: &[u8; ECDH_SECRET_SIZE]) -> Self {
        let mut msg = [0u8; 21];
        msg[0] = 1;
        msg[1] = index;
        msg[2] = 0;
        msg[3..19].copy_from_slice(handshake_key);
        msg[19] = 1;
        msg[20] = 0;

        let mut mac = <HmacSha256 as Mac>::new_from_slice(ecdh_secret).expect("HMAC key");
        mac.update(&msg);
        let h: [u8; 32] = mac.finalize().into_bytes().into();

        let mut key_base = [0u8; BLOCK_SIZE];
        let mut iv = [0u8; BLOCK_SIZE];
        key_base.copy_from_slice(&h[..16]);
        iv.copy_from_slice(&h[16..32]);

        let key_gmac_base = gen_gmac_key(0, &key_base, &iv);
        Self {
            index,
            aes_ecb: Aes128::new((&key_base).into()),
            key_base,
            iv,
            key_gmac_base,
            key_gmac_current: key_gmac_base,
            key_gmac_index_current: 0,
        }
    }

    pub fn from_raw_key_iv(key: [u8; BLOCK_SIZE], iv: [u8; BLOCK_SIZE]) -> Self {
        let key_gmac_base = gen_gmac_key(0, &key, &iv);
        Self {
            index: 0,
            aes_ecb: Aes128::new((&key).into()),
            key_base: key,
            iv,
            key_gmac_base,
            key_gmac_current: key_gmac_base,
            key_gmac_index_current: 0,
        }
    }

    /// Cifra o descifra `buf` en sitio usando CTR desde `key_pos`.
    pub fn crypt_in_place(&self, key_pos: u64, buf: &mut [u8]) {
        if buf.is_empty() {
            return;
        }
        let pad_pre = (key_pos % (BLOCK_SIZE as u64)) as usize;
        let mut counter = key_pos / (BLOCK_SIZE as u64);
        let mut offset = 0usize;
        while offset < buf.len() {
            let ctr_block = counter_add(&self.iv, counter);
            let mut ks = ctr_block.into();
            self.aes_ecb.encrypt_block(&mut ks);

            let skip = if offset == 0 { pad_pre } else { 0 };
            let take = (BLOCK_SIZE - skip).min(buf.len() - offset);
            for i in 0..take {
                buf[offset + i] ^= ks[skip + i];
            }
            offset += take;
            counter += 1;
        }
    }

    /// Calcula los 4 bytes GMAC (AES-128-GCM con IV de 16 bytes, solo AAD) sobre `aad`.
    pub fn gmac(&mut self, key_pos: u64, aad: &[u8]) -> [u8; GMAC_SIZE] {
        let key_index = key_pos.saturating_sub(1) / GMAC_KEY_REFRESH_KEY_POS;
        let tmp_key: [u8; BLOCK_SIZE];
        let gmac_key: &[u8; BLOCK_SIZE] = if key_index > self.key_gmac_index_current {
            self.key_gmac_current = gen_gmac_key(key_index, &self.key_gmac_base, &self.iv);
            self.key_gmac_index_current = key_index;
            &self.key_gmac_current
        } else if key_index < self.key_gmac_index_current {
            if key_index > 0 {
                tmp_key = gen_gmac_key(key_index, &self.key_gmac_base, &self.iv);
                &tmp_key
            } else {
                &self.key_gmac_base
            }
        } else {
            &self.key_gmac_current
        };

        let iv_pos = counter_add(&self.iv, key_pos / (BLOCK_SIZE as u64));
        raw_aes_128_gmac_iv16(gmac_key, &iv_pos, aad)
    }

    pub fn key_base(&self) -> &[u8; BLOCK_SIZE] {
        &self.key_base
    }
}

/// Calcula los 4 primeros bytes del tag AES-128-GCM con IV de 16 bytes (AAD solamente).
pub fn raw_aes_128_gmac_iv16(key: &[u8; BLOCK_SIZE], iv16: &[u8; BLOCK_SIZE], aad: &[u8]) -> [u8; GMAC_SIZE] {
    let full = raw_aes_128_gmac_iv16_full(key, iv16, aad);
    [full[0], full[1], full[2], full[3]]
}

/// Calcula los 16 bytes completos del tag AES-128-GCM con IV de 16 bytes (AAD solamente).
pub fn raw_aes_128_gmac_iv16_full(key: &[u8; BLOCK_SIZE], iv16: &[u8; BLOCK_SIZE], aad: &[u8]) -> [u8; 16] {
    let gcm = Aes128GcmIv16::new(key.into());
    let mut empty: [u8; 0] = [];
    let tag = gcm
        .encrypt_in_place_detached(iv16.into(), aad, &mut empty)
        .expect("GCM AAD-only never fails");
    tag.into()
}

#[inline]
pub fn seq32_gt(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000_0000
}

#[inline]
pub fn seq32_lt(a: u32, b: u32) -> bool {
    a != b && b.wrapping_sub(a) < 0x8000_0000
}

#[inline]
pub fn seq16_gt(a: u16, b: u16) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000
}

#[inline]
pub fn seq16_lt(a: u16, b: u16) -> bool {
    a != b && b.wrapping_sub(a) < 0x8000
}

/// Mantiene la parte alta de `key_pos` de 64 bits ante wrap-around de 32 bits (`ChiakiKeyState`).
#[derive(Debug, Default, Clone)]
pub struct KeyState {
    pub prev: u64,
}

impl KeyState {
    pub fn request_pos(&mut self, low: u32, commit: bool) -> u64 {
        let prev_low = self.prev as u32;
        let mut high = (self.prev >> 32) as u32;
        if seq32_gt(low, prev_low) && low < prev_low {
            high = high.wrapping_add(1);
        } else if seq32_lt(low, prev_low) && low > prev_low && high > 0 {
            high -= 1;
        }
        let res = ((high as u64) << 32) | (low as u64);
        if commit {
            self.prev = res;
        }
        res
    }

    pub fn commit(&mut self, prev: u64) {
        self.prev = prev;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_128_gmac_iv16_coincide_con_openssl() {
        let key: [u8; 16] = core::array::from_fn(|i| i as u8);
        let iv16: [u8; 16] = core::array::from_fn(|i| (16 + i) as u8);
        let aad = b"Hola Takion PS5 packet sample 1234567890";
        let tag = raw_aes_128_gmac_iv16_full(&key, &iv16, aad);
        let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "2932d27b11fa1cd76b5f5e1ba35213de");
    }

    #[test]
    fn gkcrypt_ctr_y_ecdh_funcionan() {
        let hs = [0x42u8; 16];
        let a = TakionEcdh::from_secret_bytes(&[0x11u8; 32]).unwrap();
        let b = TakionEcdh::from_secret_bytes(&[0x22u8; 32]).unwrap();
        let (pub_a, sig_a) = a.local_pub_and_sig(&hs).unwrap();
        let (pub_b, _sig_b) = b.local_pub_and_sig(&hs).unwrap();
        assert_eq!(pub_a.len(), 65);
        assert_eq!(pub_a[0], 0x04);
        assert_eq!(sig_a.len(), 32);

        let sec_a = a.derive_secret(&pub_b).unwrap();
        let sec_b = b.derive_secret(&pub_a).unwrap();
        assert_eq!(sec_a, sec_b);

        let enc_ctx = GkCrypt::new(2, &hs, &sec_a);
        let dec_ctx = GkCrypt::new(2, &hs, &sec_b);
        let orig = b"Paquete de prueba video Takion 1234567890abcdef!";
        let mut buf = orig.to_vec();
        enc_ctx.crypt_in_place(0x13, &mut buf);
        assert_ne!(&buf[..], &orig[..]);
        dec_ctx.crypt_in_place(0x13, &mut buf);
        assert_eq!(&buf[..], &orig[..]);
    }
}
