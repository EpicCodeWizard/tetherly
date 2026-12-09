//! The stream 96 codecs iOS sends: ALAC (`ct` 2, Apple Lossless, audio-only AirPlay), AAC-LC
//! (`ct` 4), AAC-ELD (`ct` 8, while mirroring and from some apps) and L16 PCM (`ct` 1). All are
//! 44.1 kHz stereo. ALAC through the pure Rust `alac` crate; AAC through libfdk-aac (static,
//! built into tetherly.exe). Output is interleaved stereo s16.

use fdk_aac_sys as fdk;

pub const RATE: u32 = 44100;
pub const CHANNELS: u32 = 2;

/// AudioSpecificConfig of AAC-LC 44.1 kHz stereo (UxPlay's `codec_data`).
pub const ASC_AAC_LC: [u8; 2] = [0x12, 0x10];
/// AudioSpecificConfig of AAC-ELD 44.1 kHz stereo with 480-sample frames.
pub const ASC_AAC_ELD: [u8; 4] = [0xf8, 0xe8, 0x50, 0x00];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Pcm,
    Alac,
    AacLc,
    AacEld,
}

impl Format {
    /// SETUP's `ct` (compression type) of a type 96 stream.
    pub fn from_ct(ct: i128) -> Option<Format> {
        Some(match ct {
            1 => Format::Pcm,
            2 => Format::Alac,
            4 => Format::AacLc,
            8 => Format::AacEld,
            _ => return None,
        })
    }

    /// Samples per channel in one packet when SETUP gives no `spf`.
    pub fn default_frames(self) -> u32 {
        match self {
            Format::Pcm | Format::Alac => 352,
            Format::AacLc => 1024,
            Format::AacEld => 480,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Format::Pcm => "PCM",
            Format::Alac => "ALAC",
            Format::AacLc => "AAC-LC",
            Format::AacEld => "AAC-ELD",
        }
    }
}

struct Fdk(fdk::HANDLE_AACDECODER);

impl Fdk {
    fn open(asc: &[u8]) -> Result<Fdk, String> {
        // SAFETY: plain libfdk calls; the handle is owned by the returned value.
        unsafe {
            let h = fdk::aacDecoder_Open(fdk::TRANSPORT_TYPE_TT_MP4_RAW, 1);
            if h.is_null() {
                return Err("AAC decoder did not open".into());
            }
            let d = Fdk(h);
            let mut conf = asc.to_vec();
            let mut p = conf.as_mut_ptr();
            let len = conf.len() as u32;
            let r = fdk::aacDecoder_ConfigRaw(h, &mut p, &len);
            if r != fdk::AAC_DECODER_ERROR_AAC_DEC_OK {
                return Err(format!("AAC decoder config: error 0x{r:x}"));
            }
            Ok(d)
        }
    }

    /// One access unit into `out`; the number of samples written (all channels).
    fn decode(&mut self, au: &[u8], out: &mut [i16]) -> Result<usize, String> {
        // SAFETY: the input pointer and length describe `au`; libfdk copies it into its own
        // buffer and never writes through it. `out` is sized for the largest frame.
        unsafe {
            let mut p = au.as_ptr() as *mut u8;
            let len = au.len() as u32;
            let mut valid = len;
            let r = fdk::aacDecoder_Fill(self.0, &mut p, &len, &mut valid);
            if r != fdk::AAC_DECODER_ERROR_AAC_DEC_OK {
                return Err(format!("AAC fill: error 0x{r:x}"));
            }
            let r = fdk::aacDecoder_DecodeFrame(self.0, out.as_mut_ptr(), out.len() as i32, 0);
            if r != fdk::AAC_DECODER_ERROR_AAC_DEC_OK {
                return Err(format!("AAC decode: error 0x{r:x}"));
            }
            let info = fdk::aacDecoder_GetStreamInfo(self.0);
            if info.is_null() {
                return Err("AAC decode: no stream info".into());
            }
            let n = ((*info).frameSize.max(0) * (*info).numChannels.max(0)) as usize;
            Ok(n.min(out.len()))
        }
    }
}

impl Drop for Fdk {
    fn drop(&mut self) {
        // SAFETY: the handle came from aacDecoder_Open and is closed once.
        unsafe { fdk::aacDecoder_Close(self.0) };
    }
}

enum Inner {
    Pcm,
    Alac(Box<alac::Decoder>),
    Aac(Fdk),
}

pub struct Decoder {
    format: Format,
    frames: u32,
    inner: Inner,
    out: Vec<i16>,
}

impl Decoder {
    pub fn new(format: Format) -> Result<Decoder, String> {
        Decoder::with_frames(format, format.default_frames())
    }

    /// `frames`: SETUP's `spf`, samples per channel in one packet.
    pub fn with_frames(format: Format, frames: u32) -> Result<Decoder, String> {
        if !(64..=8192).contains(&frames) {
            return Err(format!("{} with {frames} samples per packet", format.name()));
        }
        let inner = match format {
            Format::Pcm => Inner::Pcm,
            Format::Alac => {
                // RAOP's fmtp: frame length, version, bit depth, pb, mb, kb, channels, max run,
                // max frame bytes, average bit rate, rate (Apple's defaults for 16-bit stereo)
                let fmtp = format!("{frames} 0 16 40 10 14 2 255 0 0 {RATE}");
                let info = alac::StreamInfo::from_sdp_format_parameters(&fmtp).map_err(|e| format!("ALAC config: {e:?}"))?;
                Inner::Alac(Box::new(alac::Decoder::new(info)))
            }
            Format::AacLc => Inner::Aac(Fdk::open(&ASC_AAC_LC)?),
            Format::AacEld => Inner::Aac(Fdk::open(&ASC_AAC_ELD)?),
        };
        // AAC-LC frames are 1024; leave room for the largest any decoder reports
        let cap = (frames.max(2048) * CHANNELS) as usize;
        Ok(Decoder { format, frames, inner, out: vec![0; cap] })
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// One decrypted packet payload to interleaved stereo s16.
    pub fn decode(&mut self, payload: &[u8]) -> Result<&[i16], String> {
        let n = match &mut self.inner {
            Inner::Pcm => {
                // L16: big-endian
                let n = (payload.len() / 2).min(self.out.len()) & !1;
                for (o, b) in self.out[..n].iter_mut().zip(payload.chunks_exact(2)) {
                    *o = i16::from_be_bytes([b[0], b[1]]);
                }
                n
            }
            Inner::Alac(d) => d.decode_packet(payload, &mut self.out).map_err(|e| format!("ALAC: {e:?}"))?.len(),
            Inner::Aac(d) => d.decode(payload, &mut self.out)?,
        };
        Ok(&self.out[..n])
    }

    /// One packet's worth of silence (the phone's empty marker packets).
    pub fn silence(&mut self) -> &[i16] {
        let n = (self.frames * CHANNELS) as usize;
        self.out[..n].fill(0);
        &self.out[..n]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MSB-first bit writer for hand-built ALAC frames.
    struct Bits {
        out: Vec<u8>,
        n: usize,
    }

    impl Bits {
        fn put(&mut self, v: u32, bits: usize) {
            for i in (0..bits).rev() {
                if self.n % 8 == 0 {
                    self.out.push(0);
                }
                if (v >> i) & 1 != 0 {
                    *self.out.last_mut().unwrap() |= 0x80 >> (self.n % 8);
                }
                self.n += 1;
            }
        }
    }

    /// An uncompressed ("escape") ALAC stereo frame with an explicit sample count.
    fn alac_escape(samples: &[(i16, i16)]) -> Vec<u8> {
        let mut b = Bits { out: Vec::new(), n: 0 };
        b.put(1, 3); // channel pair element
        b.put(0, 4); // element instance tag
        b.put(0, 12); // unused
        b.put(1, 1); // partial frame: the count follows
        b.put(0, 2); // no shifted bytes
        b.put(1, 1); // escape: not compressed
        b.put(samples.len() as u32, 32);
        for &(l, r) in samples {
            b.put(l as u16 as u32, 16);
            b.put(r as u16 as u32, 16);
        }
        b.put(7, 3); // end
        b.out
    }

    #[test]
    fn formats_from_ct() {
        assert_eq!(Format::from_ct(2), Some(Format::Alac));
        assert_eq!(Format::from_ct(8), Some(Format::AacEld));
        assert_eq!(Format::from_ct(4), Some(Format::AacLc));
        assert_eq!(Format::from_ct(1), Some(Format::Pcm));
        assert_eq!(Format::from_ct(3), None);
        assert_eq!(Format::AacEld.default_frames(), 480);
        assert!(Decoder::with_frames(Format::Alac, 0).is_err());
    }

    #[test]
    fn alac_uncompressed_frame() {
        let mut d = Decoder::new(Format::Alac).unwrap();
        let s = [(1000i16, -1000i16), (-32768, 32767), (5, -6)];
        let pcm = d.decode(&alac_escape(&s)).unwrap().to_vec();
        assert_eq!(pcm, [1000, -1000, -32768, 32767, 5, -6]);
        assert!(d.decode(&[0xff, 0xff]).is_err(), "garbage is an error, not a panic");
        assert_eq!(d.silence().len(), 704);
    }

    #[test]
    fn pcm_is_big_endian() {
        let mut d = Decoder::new(Format::Pcm).unwrap();
        assert_eq!(d.decode(&[0x01, 0x02, 0xff, 0xfe, 0x7f]).unwrap(), [0x0102, -2]);
    }

    /// AAC-LC and AAC-ELD: libfdk's own encoder to the receiver's decoder (raw access units,
    /// the receiver's fixed configs), a tone survives.
    #[test]
    fn aac_round_trip() {
        for (format, aot, granule) in [
            (Format::AacEld, fdk::AUDIO_OBJECT_TYPE_AOT_ER_AAC_ELD as u32, 480u32),
            (Format::AacLc, fdk::AUDIO_OBJECT_TYPE_AOT_AAC_LC as u32, 1024),
        ] {
            let (mut enc, asc) = encoder(aot, granule);
            if format == Format::AacEld {
                assert_eq!(asc, ASC_AAC_ELD, "the encoder's ELD config is the one assumed");
            }
            let mut d = Decoder::new(format).unwrap();
            let mut loud = 0i32;
            let mut n = 0;
            for f in 0..30u32 {
                let tone: Vec<i16> = (0..granule)
                    .flat_map(|i| {
                        let t = (f * granule + i) as f32 / RATE as f32;
                        let v = (8000.0 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin()) as i16;
                        [v, v]
                    })
                    .collect();
                if let Some(au) = encode(&mut enc, &tone) {
                    let pcm = d.decode(&au).unwrap();
                    assert_eq!(pcm.len(), (granule * 2) as usize, "{format:?}");
                    n += 1;
                    if n > 5 {
                        loud = loud.max(pcm.iter().map(|&v| (v as i32).abs()).max().unwrap());
                    }
                }
            }
            assert!(n >= 25 && loud > 3000, "{format:?}: {n} frames, peak {loud}");
            unsafe { fdk::aacEncClose(&mut enc) };
        }
    }

    fn encoder(aot: u32, granule: u32) -> (fdk::HANDLE_AACENCODER, Vec<u8>) {
        let mut h: fdk::HANDLE_AACENCODER = std::ptr::null_mut();
        // SAFETY: plain libfdk calls on a handle the test owns.
        unsafe {
            assert_eq!(fdk::aacEncOpen(&mut h, 0, 2), fdk::AACENC_ERROR_AACENC_OK);
            for (p, v) in [
                (fdk::AACENC_PARAM_AACENC_AOT, aot),
                (fdk::AACENC_PARAM_AACENC_SAMPLERATE, RATE),
                (fdk::AACENC_PARAM_AACENC_CHANNELMODE, 2),
                (fdk::AACENC_PARAM_AACENC_GRANULE_LENGTH, granule),
                (fdk::AACENC_PARAM_AACENC_TRANSMUX, 0),
                (fdk::AACENC_PARAM_AACENC_BITRATE, 128_000),
            ] {
                assert_eq!(fdk::aacEncoder_SetParam(h, p, v), fdk::AACENC_ERROR_AACENC_OK, "param {p}");
            }
            assert_eq!(fdk::aacEncEncode(h, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null_mut()), fdk::AACENC_ERROR_AACENC_OK);
            let mut info: fdk::AACENC_InfoStruct = std::mem::zeroed();
            assert_eq!(fdk::aacEncInfo(h, &mut info), fdk::AACENC_ERROR_AACENC_OK);
            (h, info.confBuf[..info.confSize as usize].to_vec())
        }
    }

    fn encode(h: &mut fdk::HANDLE_AACENCODER, pcm: &[i16]) -> Option<Vec<u8>> {
        use std::ffi::c_void;
        let mut out = vec![0u8; 4096];
        let mut inp = pcm.as_ptr() as *mut i16;
        let mut in_id: i32 = fdk::AACENC_BufferIdentifier_IN_AUDIO_DATA as i32;
        let mut in_size: i32 = (pcm.len() * 2) as i32;
        let mut in_el: i32 = 2;
        let in_desc = fdk::AACENC_BufDesc { numBufs: 1, bufs: &mut inp as *mut _ as *mut *mut c_void, bufferIdentifiers: &mut in_id, bufSizes: &mut in_size, bufElSizes: &mut in_el };
        let mut outp = out.as_mut_ptr();
        let mut out_id: i32 = fdk::AACENC_BufferIdentifier_OUT_BITSTREAM_DATA as i32;
        let mut out_size: i32 = out.len() as i32;
        let mut out_el: i32 = 1;
        let out_desc = fdk::AACENC_BufDesc { numBufs: 1, bufs: &mut outp as *mut _ as *mut *mut c_void, bufferIdentifiers: &mut out_id, bufSizes: &mut out_size, bufElSizes: &mut out_el };
        let in_args = fdk::AACENC_InArgs { numInSamples: pcm.len() as i32, numAncBytes: 0 };
        // SAFETY: the descriptors point at live buffers of the stated sizes.
        let mut out_args: fdk::AACENC_OutArgs = unsafe { std::mem::zeroed() };
        let r = unsafe { fdk::aacEncEncode(*h, &in_desc, &out_desc, &in_args, &mut out_args) };
        assert_eq!(r, fdk::AACENC_ERROR_AACENC_OK);
        (out_args.numOutBytes > 0).then(|| out[..out_args.numOutBytes as usize].to_vec())
    }
}
