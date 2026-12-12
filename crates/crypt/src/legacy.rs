//! Revisions 2 to 4: ISO 32000-1 algorithms 2 to 7 (MD5 and RC4 key
//! derivation, `/O` and `/U`, user and owner authentication).

use md5::{Digest, Md5};
use zeroize::Zeroizing;

use crate::rc4;

/// The standard 32-byte password padding (ISO 32000-1 7.6.3.3).
pub(crate) const PAD: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

/// What the algorithms read from the encryption dictionary and trailer.
pub(crate) struct Params<'a> {
    /// 2, 3, or 4.
    pub revision: u8,
    /// File key length in bytes, 5 for revision 2 and 5..=16 otherwise.
    pub key_len: usize,
    pub o: &'a [u8; 32],
    pub p: i32,
    pub id0: &'a [u8],
    pub encrypt_metadata: bool,
}

fn pad_password(password: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut out = Zeroizing::new(PAD);
    let n = password.len().min(32);
    out[..n].copy_from_slice(&password[..n]);
    out[n..].copy_from_slice(&PAD[..32 - n]);
    out
}

/// MD5 of `password` padded to 32 bytes (ISO 32000-1 7.6.3.3) followed by
/// `rest`. The message and its MD5 padding are built in one zeroized buffer
/// and hashed with the block function itself, so no hasher's block buffer is
/// left holding the password.
fn md5_padded(password: &[u8], rest: &[&[u8]]) -> [u8; 16] {
    let length = 32 + rest.iter().map(|part| part.len()).sum::<usize>();
    let padded = (length + 9).div_ceil(64) * 64;
    let mut message = Zeroizing::new(Vec::with_capacity(padded));
    let n = password.len().min(32);
    message.extend_from_slice(&password[..n]);
    message.extend_from_slice(&PAD[..32 - n]);
    for part in rest {
        message.extend_from_slice(part);
    }
    message.push(0x80);
    message.resize(padded - 8, 0);
    message.extend_from_slice(&(length as u64 * 8).to_le_bytes());
    let mut state = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    md5::block_api::compress(&mut state, message.as_chunks::<64>().0);
    let mut out = [0u8; 16];
    for (bytes, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *bytes = word.to_le_bytes();
    }
    out
}

fn rehash_50(hash: [u8; 16], n: usize) -> [u8; 16] {
    // Adobe hashes only the first n bytes each round (qpdf, MuPDF, PDFBox
    // agree); hashing all 16 makes 40-bit R3 owner passwords fail in Acrobat.
    (0..50).fold(hash, |h, _| Md5::digest(&h[..n]).into())
}

fn xor_key(key: &[u8], i: u8) -> Vec<u8> {
    key.iter().map(|b| b ^ i).collect()
}

/// Algorithm 2: the file key from the user password.
pub(crate) fn file_key(params: &Params<'_>, user_password: &[u8]) -> Vec<u8> {
    let permissions = (params.p as u32).to_le_bytes();
    let metadata: &[u8] = if params.revision >= 4 && !params.encrypt_metadata {
        &[0xff; 4]
    } else {
        &[]
    };
    let mut hash = md5_padded(
        user_password,
        &[params.o, &permissions, params.id0, metadata],
    );
    let n = params.key_len;
    if params.revision >= 3 {
        hash = rehash_50(hash, n);
    }
    hash[..n].to_vec()
}

/// Algorithm 3 steps a to d: the RC4 key derived from the owner password.
fn owner_key(revision: u8, key_len: usize, owner_password: &[u8]) -> Vec<u8> {
    let mut hash = md5_padded(owner_password, &[]);
    if revision >= 3 {
        hash = rehash_50(hash, key_len);
    }
    hash[..key_len].to_vec()
}

/// Algorithm 3: the `/O` entry. An empty owner password means the user
/// password doubles as owner password.
pub(crate) fn compute_o(
    revision: u8,
    key_len: usize,
    owner_password: &[u8],
    user_password: &[u8],
) -> [u8; 32] {
    let owner_password = if owner_password.is_empty() {
        user_password
    } else {
        owner_password
    };
    let key = owner_key(revision, key_len, owner_password);
    let mut data = rc4::apply(&key, &*pad_password(user_password));
    if revision >= 3 {
        for i in 1..=19 {
            data = rc4::apply(&xor_key(&key, i), &data);
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&data);
    out
}

/// Algorithms 4 (revision 2) and 5 (revision 3 and 4): the `/U` entry.
pub(crate) fn compute_u(params: &Params<'_>, file_key: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    if params.revision == 2 {
        out.copy_from_slice(&rc4::apply(file_key, &PAD));
    } else {
        let mut md5 = Md5::new();
        md5.update(PAD);
        md5.update(params.id0);
        let mut data = rc4::apply(file_key, &md5.finalize());
        for i in 1..=19 {
            data = rc4::apply(&xor_key(file_key, i), &data);
        }
        // The remaining 16 bytes are arbitrary padding.
        out[..16].copy_from_slice(&data);
    }
    out
}

/// Algorithm 6: the file key when `password` is the user password.
pub(crate) fn check_user(params: &Params<'_>, u: &[u8; 32], password: &[u8]) -> Option<Vec<u8>> {
    let key = file_key(params, password);
    let computed = compute_u(params, &key);
    let n = if params.revision == 2 { 32 } else { 16 };
    (computed[..n] == u[..n]).then_some(key)
}

/// Algorithm 7: the file key when `password` is the owner password, found by
/// recovering the padded user password from `/O`.
pub(crate) fn check_owner(params: &Params<'_>, u: &[u8; 32], password: &[u8]) -> Option<Vec<u8>> {
    let key = owner_key(params.revision, params.key_len, password);
    let mut user_password = Zeroizing::new(params.o.to_vec());
    if params.revision == 2 {
        user_password = Zeroizing::new(rc4::apply(&key, &user_password));
    } else {
        for i in (0..=19).rev() {
            user_password = Zeroizing::new(rc4::apply(&xor_key(&key, i), &user_password));
        }
    }
    check_user(params, u, &user_password)
}

/// Algorithm 1: the per-object key; `aes` appends the `sAlT` bytes.
pub(crate) fn object_key(file_key: &[u8], num: u32, generation: u16, aes: bool) -> Vec<u8> {
    let mut md5 = Md5::new();
    md5.update(file_key);
    md5.update(&num.to_le_bytes()[..3]);
    md5.update(generation.to_le_bytes());
    if aes {
        md5.update(b"sAlT");
    }
    let hash = md5.finalize();
    let n = (file_key.len() + 5).min(16);
    hash[..n].to_vec()
}

#[cfg(test)]
mod tests {
    use md5::{Digest, Md5};

    use super::{PAD, md5_padded};

    #[test]
    fn the_zeroized_block_hash_is_md5_of_the_padded_password_and_the_rest() {
        // Passwords shorter than, equal to and longer than 32 bytes; messages that end
        // before, at and past the 55-byte point where MD5 padding needs a second block.
        for password_len in [0, 1, 31, 32, 40] {
            let password: Vec<u8> = (0..password_len).map(|i| (i * 7 + 3) as u8).collect();
            for rest_len in [0, 23, 24, 32, 36, 100] {
                let rest: Vec<u8> = (0..rest_len).map(|i| (i * 13 + 5) as u8).collect();
                let n = password.len().min(32);
                let mut whole = password[..n].to_vec();
                whole.extend_from_slice(&PAD[..32 - n]);
                whole.extend_from_slice(&rest);
                let expected: [u8; 16] = Md5::digest(&whole).into();
                assert_eq!(
                    md5_padded(&password, &[&rest[..rest_len / 2], &rest[rest_len / 2..]]),
                    expected,
                    "password {password_len} bytes, rest {rest_len} bytes"
                );
            }
        }
    }
}
