//! Pure-Rust GF(2^8) systematic Cauchy Reed-Solomon FEC for media datagram loss recovery.

use bytes::{Bytes, BytesMut};

use crate::TransportError;

/// Maximum total shards (`data + parity`) supported in GF(2^8) Cauchy RS coding.
pub const MAX_FEC_TOTAL_SHARDS: usize = 255;

/// Trailing bytes appended to each parity shard recording the true length of the last data shard.
pub const FEC_PARITY_TRAILER_LEN: usize = 2;

const GF_EXP_TABLE: [u8; 512] = build_exp_table();
const GF_LOG_TABLE: [u8; 256] = build_log_table();

const fn build_exp_table() -> [u8; 512] {
    let mut exp = [0u8; 512];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= 0x11D;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];
    exp
}

const fn build_log_table() -> [u8; 256] {
    let exp = build_exp_table();
    let mut log = [0u8; 256];
    let mut i = 0;
    while i < 255 {
        log[exp[i] as usize] = i as u8;
        i += 1;
    }
    log
}

#[inline]
const fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        GF_EXP_TABLE[GF_LOG_TABLE[a as usize] as usize + GF_LOG_TABLE[b as usize] as usize]
    }
}

#[inline]
const fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        0
    } else {
        GF_EXP_TABLE[255 - GF_LOG_TABLE[a as usize] as usize]
    }
}

#[inline]
const fn cauchy_coeff(parity_row: usize, data_col: usize, parity_count: usize) -> u8 {
    let x = parity_row as u8;
    let y = (parity_count + data_col) as u8;
    gf_inv(x ^ y)
}

/// Adaptive FEC redundancy policy balancing recovery robustness against clean-LAN overhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecPolicy {
    /// Master switch enabling parity shard generation.
    pub enabled: bool,
    /// Hard cap on parity shards attached to a single frame.
    pub max_parity_shards: u16,
    /// Minimum parity shards attached to IDR keyframes even at zero observed loss.
    pub min_keyframe_parity: u16,
}

impl Default for FecPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_parity_shards: 32,
            min_keyframe_parity: 0,
        }
    }
}

impl FecPolicy {
    /// Computes the number of FEC parity shards to attach for a frame.
    #[must_use]
    pub fn compute_parity_shards(
        &self,
        data_shards: u16,
        is_keyframe: bool,
        loss_rate_ppm: u32,
    ) -> u16 {
        if !self.enabled || data_shards == 0 || usize::from(data_shards) >= MAX_FEC_TOTAL_SHARDS {
            return 0;
        }
        let max_by_gf = (MAX_FEC_TOTAL_SHARDS - usize::from(data_shards)) as u16;
        let hard_cap = self.max_parity_shards.min(max_by_gf);
        if hard_cap == 0 {
            return 0;
        }
        if loss_rate_ppm == 0 {
            return if is_keyframe {
                self.min_keyframe_parity.min(hard_cap)
            } else {
                0
            };
        }
        let loss_ratio = (loss_rate_ppm as f64) / 1_000_000.0;
        let boost = if is_keyframe { 0.10 } else { 0.05 };
        let ratio = (loss_ratio * 2.0 + boost).clamp(0.10, 0.50);
        let raw = (f64::from(data_shards) * ratio).ceil() as u16;
        raw.max(if is_keyframe {
            self.min_keyframe_parity.max(1)
        } else {
            1
        })
        .min(hard_cap)
    }
}

/// Encodes `parity_count` systematic Cauchy RS parity shards for `data_shards`.
///
/// The last data shard may be shorter than `data_shards[0]`; its exact length is recorded in a
/// 2-byte big-endian trailer appended to every parity shard so data shards incur zero overhead.
///
/// # Errors
/// Returns [`TransportError::InvalidConfig`] if shard counts or shard lengths violate RS bounds.
pub fn fec_encode_parity(
    data_shards: &[&[u8]],
    parity_count: usize,
) -> Result<Vec<Bytes>, TransportError> {
    if parity_count == 0 {
        return Ok(Vec::new());
    }
    let k = data_shards.len();
    if k == 0 || k + parity_count > MAX_FEC_TOTAL_SHARDS {
        return Err(TransportError::InvalidConfig {
            reason: format!("invalid FEC geometry: k={k}, m={parity_count}"),
        });
    }
    let shard_len = data_shards[0].len();
    let last_len = data_shards[k - 1].len();
    if last_len > shard_len || data_shards[..k - 1].iter().any(|s| s.len() != shard_len) {
        return Err(TransportError::InvalidConfig {
            reason: "non-last FEC data shards must have equal length and last <= shard_len"
                .to_owned(),
        });
    }
    let last_len_u16 = u16::try_from(last_len).map_err(|_| TransportError::DatagramTooLarge {
        size: last_len,
        max: usize::from(u16::MAX),
    })?;
    let trailer = last_len_u16.to_be_bytes();

    let mut out = Vec::with_capacity(parity_count);
    for row in 0..parity_count {
        let mut buf = BytesMut::zeroed(shard_len + FEC_PARITY_TRAILER_LEN);
        for (col, shard) in data_shards.iter().enumerate() {
            let coeff = cauchy_coeff(row, col, parity_count);
            if coeff == 0 {
                continue;
            }
            mul_xor_slice(&mut buf[..shard.len()], shard, coeff);
        }
        buf[shard_len..].copy_from_slice(&trailer);
        out.push(buf.freeze());
    }
    Ok(out)
}

/// Reconstructs any missing entries in `data_slots` using `parity_slots`.
///
/// Returns the number of recovered data shards (`0` when all data shards were already present).
///
/// # Errors
/// Returns [`TransportError::InvalidConfig`] when fewer than `k` total shards are available or
/// parity shard framing is malformed.
pub fn fec_reconstruct_data(
    data_slots: &mut [Option<Bytes>],
    parity_slots: &[Option<Bytes>],
) -> Result<usize, TransportError> {
    let k = data_slots.len();
    let m = parity_slots.len();
    if k == 0 || k + m > MAX_FEC_TOTAL_SHARDS {
        return Err(TransportError::InvalidConfig {
            reason: format!("invalid FEC reconstruction geometry: k={k}, m={m}"),
        });
    }
    let missing_count = data_slots.iter().filter(|s| s.is_none()).count();
    if missing_count == 0 {
        return Ok(0);
    }

    let (shard_len, last_len) = inspect_parity_geometry(parity_slots)?;
    let (rows, available) = collect_available_rows(data_slots, parity_slots, k, m, shard_len)?;
    let inv = invert_gf_matrix(&rows, k)?;

    let mut recovered = 0usize;
    for (col, slot) in data_slots.iter_mut().enumerate() {
        if slot.is_some() {
            continue;
        }
        let mut buf = BytesMut::zeroed(shard_len);
        for (row_idx, src) in available.iter().enumerate() {
            let coeff = inv[col * k + row_idx];
            if coeff == 0 {
                continue;
            }
            let copy_len = src.len().min(shard_len);
            mul_xor_slice(&mut buf[..copy_len], &src[..copy_len], coeff);
        }
        if col + 1 == k {
            buf.truncate(last_len);
        }
        *slot = Some(buf.freeze());
        recovered += 1;
    }
    Ok(recovered)
}

fn inspect_parity_geometry(
    parity_slots: &[Option<Bytes>],
) -> Result<(usize, usize), TransportError> {
    let Some(parity) = parity_slots.iter().flatten().next() else {
        return Err(TransportError::InvalidConfig {
            reason: "no parity shard available for FEC reconstruction".to_owned(),
        });
    };
    if parity.len() < FEC_PARITY_TRAILER_LEN {
        return Err(TransportError::InvalidConfig {
            reason: "FEC parity shard shorter than trailer".to_owned(),
        });
    }
    let shard_len = parity.len() - FEC_PARITY_TRAILER_LEN;
    let last_len = usize::from(u16::from_be_bytes([
        parity[shard_len],
        parity[shard_len + 1],
    ]));
    if last_len > shard_len {
        return Err(TransportError::InvalidConfig {
            reason: "FEC parity trailer last_len exceeds shard_len".to_owned(),
        });
    }
    Ok((shard_len, last_len))
}

fn collect_available_rows(
    data_slots: &[Option<Bytes>],
    parity_slots: &[Option<Bytes>],
    k: usize,
    m: usize,
    shard_len: usize,
) -> Result<(Vec<u8>, Vec<Bytes>), TransportError> {
    let mut matrix = vec![0u8; k * k];
    let mut payloads = Vec::with_capacity(k);

    for (col, slot) in data_slots.iter().enumerate() {
        let Some(bytes) = slot else {
            continue;
        };
        if payloads.len() == k {
            break;
        }
        let r = payloads.len();
        matrix[r * k + col] = 1;
        payloads.push(bytes.clone());
    }
    for (p_row, slot) in parity_slots.iter().enumerate() {
        let Some(bytes) = slot else {
            continue;
        };
        if payloads.len() == k {
            break;
        }
        if bytes.len() != shard_len + FEC_PARITY_TRAILER_LEN {
            return Err(TransportError::InvalidConfig {
                reason: "mismatched FEC parity shard length".to_owned(),
            });
        }
        let r = payloads.len();
        for col in 0..k {
            matrix[r * k + col] = cauchy_coeff(p_row, col, m);
        }
        payloads.push(bytes.slice(..shard_len));
    }
    if payloads.len() < k {
        return Err(TransportError::InvalidConfig {
            reason: format!(
                "insufficient shards for FEC: need {k}, got {}",
                payloads.len()
            ),
        });
    }
    Ok((matrix, payloads))
}

fn mul_xor_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 1 {
        for (d, s) in dst.iter_mut().zip(src.iter()) {
            *d ^= *s;
        }
        return;
    }
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        *d ^= gf_mul(*s, coeff);
    }
}

fn invert_gf_matrix(matrix: &[u8], n: usize) -> Result<Vec<u8>, TransportError> {
    let mut a = matrix.to_vec();
    let mut inv = vec![0u8; n * n];
    for i in 0..n {
        inv[i * n + i] = 1;
    }
    for col in 0..n {
        let Some(pivot_row) = (col..n).find(|&r| a[r * n + col] != 0) else {
            return Err(TransportError::InvalidConfig {
                reason: "singular FEC decoding matrix".to_owned(),
            });
        };
        if pivot_row != col {
            swap_rows(&mut a, n, col, pivot_row);
            swap_rows(&mut inv, n, col, pivot_row);
        }
        let inv_pivot = gf_inv(a[col * n + col]);
        scale_row(&mut a[col * n..(col + 1) * n], inv_pivot);
        scale_row(&mut inv[col * n..(col + 1) * n], inv_pivot);

        for row in 0..n {
            if row == col {
                continue;
            }
            let factor = a[row * n + col];
            if factor == 0 {
                continue;
            }
            eliminate_row(&mut a, n, row, col, factor);
            eliminate_row(&mut inv, n, row, col, factor);
        }
    }
    Ok(inv)
}

fn swap_rows(mat: &mut [u8], n: usize, r1: usize, r2: usize) {
    for c in 0..n {
        mat.swap(r1 * n + c, r2 * n + c);
    }
}

fn scale_row(row: &mut [u8], scalar: u8) {
    if scalar == 1 {
        return;
    }
    for v in row {
        *v = gf_mul(*v, scalar);
    }
}

fn eliminate_row(mat: &mut [u8], n: usize, target: usize, pivot: usize, factor: u8) {
    for c in 0..n {
        let p_val = mat[pivot * n + c];
        if p_val != 0 {
            mat[target * n + c] ^= gf_mul(p_val, factor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gf256_mul_and_inv_satisfy_field_identity() {
        for x in 1u8..=255 {
            assert_eq!(gf_mul(x, gf_inv(x)), 1);
            assert_eq!(gf_mul(x, 0), 0);
            assert_eq!(gf_mul(x, 1), x);
        }
    }

    #[test]
    fn fec_recovers_missing_first_middle_and_short_last_shards() {
        let orig: Vec<Bytes> = vec![
            Bytes::from_static(b"AAAA1111"),
            Bytes::from_static(b"BBBB2222"),
            Bytes::from_static(b"CCCC3333"),
            Bytes::from_static(b"DDD"),
        ];
        let refs: Vec<&[u8]> = orig.iter().map(Bytes::as_ref).collect();
        let parity = fec_encode_parity(&refs, 3).unwrap();
        assert_eq!(parity.len(), 3);

        // Drop first, middle, and short last shard; recover using all 3 parity shards.
        let mut data_slots = vec![None, Some(orig[1].clone()), None, None];
        let parity_slots: Vec<Option<Bytes>> = parity.into_iter().map(Some).collect();
        let recovered = fec_reconstruct_data(&mut data_slots, &parity_slots).unwrap();
        assert_eq!(recovered, 3);
        for (slot, expected) in data_slots.iter().zip(orig.iter()) {
            assert_eq!(slot.as_ref().unwrap(), expected);
        }
    }

    #[test]
    fn fec_rejects_insufficient_shards_and_policy_scales_with_loss() {
        let d0 = Bytes::from_static(b"1234");
        let d1 = Bytes::from_static(b"5678");
        let parity = fec_encode_parity(&[&d0, &d1], 1).unwrap();
        let mut data_slots = vec![None, None];
        let parity_slots = vec![Some(parity[0].clone())];
        assert!(fec_reconstruct_data(&mut data_slots, &parity_slots).is_err());

        let policy = FecPolicy::default();
        assert_eq!(policy.compute_parity_shards(10, false, 0), 0);
        let low = policy.compute_parity_shards(10, false, 10_000);
        let high = policy.compute_parity_shards(10, false, 150_000);
        assert!(low >= 1);
        assert!(high > low);
        assert!(policy.compute_parity_shards(255, true, 100_000) == 0);
    }
}
