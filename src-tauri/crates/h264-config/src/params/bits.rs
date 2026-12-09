//! Exp-Golomb bit reader over a NAL payload with emulation prevention removed on the fly.

use super::Reject;

pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    zeros: u32,
    cache: u64,
    left: u32,
    consumed: u64,
    overrun: bool,
}

impl<'a> BitReader<'a> {
    /// `data` is the NAL payload after the one-byte NAL header.
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, zeros: 0, cache: 0, left: 0, consumed: 0, overrun: false }
    }

    #[inline]
    fn next_byte(&mut self) -> u8 {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            if self.zeros >= 2 && b == 3 {
                self.zeros = 0;
                continue;
            }
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
            return b;
        }
        self.overrun = true;
        0
    }

    #[inline]
    pub fn u(&mut self, n: u32) -> Result<u32, Reject> {
        debug_assert!(n <= 32);
        if n == 0 {
            return Ok(0);
        }
        while self.left < n {
            self.cache = (self.cache << 8) | self.next_byte() as u64;
            self.left += 8;
        }
        if self.overrun {
            return Err(Reject::malformed("truncated"));
        }
        self.left -= n;
        self.consumed += n as u64;
        Ok(((self.cache >> self.left) & ((1u64 << n) - 1)) as u32)
    }

    #[inline]
    pub fn flag(&mut self) -> Result<bool, Reject> {
        Ok(self.u(1)? != 0)
    }

    #[inline]
    pub fn ue(&mut self) -> Result<u32, Reject> {
        let mut lz = 0u32;
        while self.u(1)? == 0 {
            lz += 1;
            if lz > 31 {
                return Err(Reject::malformed("exp-golomb code too long"));
            }
        }
        if lz == 0 {
            return Ok(0);
        }
        let v = ((1u64 << lz) - 1 + self.u(lz)? as u64).min(u32::MAX as u64);
        Ok(v as u32)
    }

    /// ue() with an inclusive upper bound.
    #[inline]
    pub fn ue_max(&mut self, max: u32, what: &'static str) -> Result<u32, Reject> {
        let v = self.ue()?;
        if v > max {
            return Err(Reject::malformed(what));
        }
        Ok(v)
    }

    #[inline]
    pub fn se(&mut self) -> Result<i32, Reject> {
        let k = self.ue()? as i64;
        let v = if k & 1 == 1 { (k + 1) / 2 } else { -(k / 2) };
        Ok(v.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
    }

    #[inline]
    pub fn se_range(&mut self, lo: i32, hi: i32, what: &'static str) -> Result<i32, Reject> {
        let v = self.se()?;
        if v < lo || v > hi {
            return Err(Reject::malformed(what));
        }
        Ok(v)
    }

    /// RBSP bits read so far.
    pub fn consumed(&self) -> u64 {
        self.consumed
    }
}

/// RBSP bit index of the rbsp_stop_one_bit, or None for an all-zero payload (more_rbsp_data()).
pub(crate) fn stop_bit_index(data: &[u8]) -> Option<u64> {
    let last = data.iter().rposition(|&b| b != 0)?;
    let mut epb = 0u64;
    let mut zeros = 0u32;
    for &b in &data[..last] {
        if zeros >= 2 && b == 3 {
            epb += 1;
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let byte = data[last];
    let rbsp_byte = last as u64 - epb;
    Some(rbsp_byte * 8 + 7 - byte.trailing_zeros() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 -> 0, 1, 2, 3, 4
        let d = [0b1010_0110, 0b0100_0010, 0b1000_0000];
        let mut r = BitReader::new(&d);
        assert_eq!(r.ue().unwrap(), 0);
        assert_eq!(r.ue().unwrap(), 1);
        assert_eq!(r.ue().unwrap(), 2);
        assert_eq!(r.ue().unwrap(), 3);
        assert_eq!(r.ue().unwrap(), 4);
    }

    #[test]
    fn signed() {
        // 010 -> +1, 011 -> -1, 00100 -> +2
        let d = [0b0100_1100, 0b1000_0000];
        let mut r = BitReader::new(&d);
        assert_eq!(r.se().unwrap(), 1);
        assert_eq!(r.se().unwrap(), -1);
        assert_eq!(r.se().unwrap(), 2);
    }

    #[test]
    fn emulation_prevention_removed() {
        let d = [0x00, 0x00, 0x03, 0x01, 0xFF];
        let mut r = BitReader::new(&d);
        assert_eq!(r.u(24).unwrap(), 0x000001);
        assert_eq!(r.u(8).unwrap(), 0xFF);
        assert!(r.u(1).is_err());
    }

    #[test]
    fn stop_bit() {
        assert_eq!(stop_bit_index(&[0x80]), Some(0));
        assert_eq!(stop_bit_index(&[0x00, 0x00, 0x03, 0x01]), Some(23));
        assert_eq!(stop_bit_index(&[0x00]), None);
    }
}
