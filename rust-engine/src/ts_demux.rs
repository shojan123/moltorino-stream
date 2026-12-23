/// Zero-dependency pure-Rust MPEG-TS demuxer for Twitch LL-HLS (H.264 Annex-B + AAC ADTS).
/// Extracts video & audio Elementary Streams with wraparound-safe 90 kHz PTS/DTS -> microseconds.

pub const TS_PACKET_SIZE: usize = 188;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

#[derive(Debug, Clone)]
pub enum DemuxPacket {
    Video {
        codec: VideoCodec,
        pts_us: i64,
        dts_us: i64,
        data: Vec<u8>,
    },
    Audio {
        pts_us: i64,
        sample_rate: u32,
        channels: u16,
        data: Vec<u8>, // Raw AAC ADTS frame(s)
    },
}

struct PesAccumulator {
    buf: Vec<u8>,
    pts_us: i64,
    dts_us: i64,
    active: bool,
}

impl PesAccumulator {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            pts_us: 0,
            dts_us: 0,
            active: false,
        }
    }

    fn clear(&mut self) {
        self.buf.clear();
        self.active = false;
    }
}

const NO_PID: u16 = 0xFFFF;

pub struct TsDemuxer {
    pmt_pid: u16,
    video_pid: u16,
    video_codec: VideoCodec,
    audio_pid: u16,
    video_pes: PesAccumulator,
    audio_pes: PesAccumulator,
    base_pts_90k: Option<u64>,
    last_unwrapped_90k: i64,
    last_sample_rate: u32,
    last_channels: u16,
    rem: [u8; TS_PACKET_SIZE],
    rem_len: usize,
}

impl TsDemuxer {
    pub fn new() -> Self {
        Self {
            pmt_pid: NO_PID,
            video_pid: NO_PID,
            video_codec: VideoCodec::H264,
            audio_pid: NO_PID,
            video_pes: PesAccumulator::new(64 * 1024),
            audio_pes: PesAccumulator::new(2048),
            base_pts_90k: None,
            last_unwrapped_90k: 0,
            last_sample_rate: 48_000,
            last_channels: 2,
            rem: [0u8; TS_PACKET_SIZE],
            rem_len: 0,
        }
    }

    pub fn push_bytes(&mut self, data: &[u8], out: &mut Vec<DemuxPacket>) {
        if data.is_empty() {
            return;
        }
        let mut cursor = 0usize;
        if self.rem_len > 0 {
            let need = TS_PACKET_SIZE - self.rem_len;
            if data.len() < need {
                self.rem[self.rem_len..self.rem_len + data.len()].copy_from_slice(data);
                self.rem_len += data.len();
                return;
            }
            self.rem[self.rem_len..TS_PACKET_SIZE].copy_from_slice(&data[..need]);
            let pkt = self.rem;
            self.rem_len = 0;
            if pkt[0] == 0x47 {
                self.process_packet(&pkt, out);
            }
            cursor = need;
        }

        // Fast path: aligned 188-byte chunks without per-field bounds checks!
        let mut slice = &data[cursor..];
        while slice.len() >= TS_PACKET_SIZE {
            if slice[0] != 0x47 {
                if let Some(rel) = slice.iter().position(|&b| b == 0x47) {
                    slice = &slice[rel..];
                    continue;
                } else {
                    return;
                }
            }
            let (head, tail) = slice.split_at(TS_PACKET_SIZE);
            let pkt: &[u8; TS_PACKET_SIZE] = head.try_into().unwrap();
            self.process_packet(pkt, out);
            slice = tail;
        }
        if !slice.is_empty() {
            if let Some(rel) = slice.iter().position(|&b| b == 0x47) {
                let aligned = &slice[rel..];
                self.rem[..aligned.len()].copy_from_slice(aligned);
                self.rem_len = aligned.len();
            }
        }
    }

    #[cfg(test)]
    pub fn flush(&mut self, out: &mut Vec<DemuxPacket>) {
        self.emit_video(out);
        self.emit_audio(out);
    }

    #[inline(always)]
    fn process_packet(&mut self, pkt: &[u8; TS_PACKET_SIZE], out: &mut Vec<DemuxPacket>) {
        let b1 = pkt[1];
        if (b1 & 0x80) != 0 {
            return;
        }
        let afc = (pkt[3] >> 4) & 0x03;
        if (afc & 0x01) == 0 {
            return;
        }
        let pusi = (b1 & 0x40) != 0;
        let pid = (((b1 & 0x1F) as u16) << 8) | (pkt[2] as u16);

        let offset = if (afc & 0x02) != 0 {
            let o = 5 + pkt[4] as usize;
            if o >= TS_PACKET_SIZE {
                return;
            }
            o
        } else {
            4
        };
        let payload = &pkt[offset..TS_PACKET_SIZE];

        // Hot path first: ~97% of TS packets are video continuations (!pusi)
        if pid == self.video_pid {
            if !pusi {
                if self.video_pes.active && self.video_pes.buf.len() < 2 * 1024 * 1024 {
                    self.video_pes.buf.extend_from_slice(payload);
                }
            } else {
                self.handle_pes_start(payload, true, out);
            }
        } else if pid == self.audio_pid {
            if !pusi {
                if self.audio_pes.active && self.audio_pes.buf.len() < 2 * 1024 * 1024 {
                    self.audio_pes.buf.extend_from_slice(payload);
                }
            } else {
                self.handle_pes_start(payload, false, out);
            }
        } else if pid == 0x0000 {
            self.parse_pat(payload, pusi);
        } else if pid == self.pmt_pid {
            self.parse_pmt(payload, pusi);
        }
    }

    fn parse_pat(&mut self, payload: &[u8], pusi: bool) {
        if !pusi || payload.is_empty() {
            return;
        }
        let ptr = payload[0] as usize;
        let start = 1 + ptr;
        if start + 8 > payload.len() {
            return;
        }
        let sec = &payload[start..];
        if sec[0] != 0x00 {
            return;
        }
        let sec_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
        let end = (3 + sec_len).min(sec.len()).saturating_sub(4); // exclude CRC32
        let mut i = 8;
        while i + 4 <= end {
            let prog_num = ((sec[i] as u16) << 8) | (sec[i + 1] as u16);
            let pmt_pid = (((sec[i + 2] & 0x1F) as u16) << 8) | (sec[i + 3] as u16);
            if prog_num != 0 {
                self.pmt_pid = pmt_pid;
                return;
            }
            i += 4;
        }
    }

    fn parse_pmt(&mut self, payload: &[u8], pusi: bool) {
        if !pusi || payload.is_empty() {
            return;
        }
        let ptr = payload[0] as usize;
        let start = 1 + ptr;
        if start + 12 > payload.len() {
            return;
        }
        let sec = &payload[start..];
        if sec[0] != 0x02 {
            return;
        }
        let sec_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
        let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | (sec[11] as usize);
        let end = (3 + sec_len).min(sec.len()).saturating_sub(4);
        let mut i = 12 + prog_info_len;
        while i + 5 <= end {
            let stream_type = sec[i];
            let es_pid = (((sec[i + 1] & 0x1F) as u16) << 8) | (sec[i + 2] as u16);
            let es_info_len = (((sec[i + 3] & 0x0F) as usize) << 8) | (sec[i + 4] as usize);
            match stream_type {
                0x1B => {
                    self.video_pid = es_pid;
                    self.video_codec = VideoCodec::H264;
                }
                0x24 => {
                    self.video_pid = es_pid;
                    self.video_codec = VideoCodec::Hevc;
                }
                0x0F => {
                    self.audio_pid = es_pid;
                }
                _ => {}
            }
            i += 5 + es_info_len;
        }
    }

    /// Signed 33-bit modular PTS unwrapping: handles out-of-order B-frames AND
    /// interleaved audio/video seamlessly across the 2^33 (~26.5h) clock wraparound!
    fn pts90k_to_us(&mut self, pts: u64) -> i64 {
        let pts33 = pts & 0x1_FFFF_FFFF;
        if self.base_pts_90k.is_none() {
            self.base_pts_90k = Some(pts33);
            self.last_unwrapped_90k = 0;
            return 0;
        }
        let prev33 = (self.base_pts_90k.unwrap() as i64 + self.last_unwrapped_90k) as u64 & 0x1_FFFF_FFFF;
        // Signed 33-bit difference in [-2^32, +2^32 - 1]
        let diff_signed = (((pts33.wrapping_sub(prev33)) << 31) as i64) >> 31;
        let unwrapped = self.last_unwrapped_90k + diff_signed;
        // Advance monotonic anchor only on forward progress so B-frame reordering never double-wraps
        if diff_signed > 0 {
            self.last_unwrapped_90k = unwrapped;
        }
        (unwrapped * 100) / 9
    }

    fn handle_pes_start(
        &mut self,
        payload: &[u8],
        is_video: bool,
        out: &mut Vec<DemuxPacket>,
    ) {
        if is_video {
            self.emit_video(out);
        } else {
            self.emit_audio(out);
        }

        // Parse PES header (00 00 01 <stream_id> <len_hi> <len_lo> <flags1> <flags2> <hdr_len>)
        if payload.len() < 9 || payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
            return;
        }
        let flags2 = payload[7];
        let hdr_len = payload[8] as usize;
        let data_start = 9 + hdr_len;
        if data_start > payload.len() {
            return;
        }

        let mut pts_us = if is_video {
            self.video_pes.pts_us
        } else {
            self.audio_pes.pts_us
        };
        let mut dts_us = pts_us;

        let has_pts = (flags2 & 0x80) != 0;
        let has_dts = (flags2 & 0x40) != 0;
        if has_pts && payload.len() >= 14 {
            if let Some(p) = decode_ts_33(&payload[9..14]) {
                pts_us = self.pts90k_to_us(p);
                dts_us = pts_us;
            }
        }
        if has_pts && has_dts && payload.len() >= 19 {
            if let Some(d) = decode_ts_33(&payload[14..19]) {
                dts_us = self.pts90k_to_us(d);
            }
        }

        let acc = if is_video {
            &mut self.video_pes
        } else {
            &mut self.audio_pes
        };
        acc.clear();
        acc.active = true;
        acc.pts_us = pts_us;
        acc.dts_us = dts_us;
        acc.buf.extend_from_slice(&payload[data_start..]);
    }

    #[inline]
    fn emit_video(&mut self, out: &mut Vec<DemuxPacket>) {
        if self.video_pes.active && !self.video_pes.buf.is_empty() {
            let next_cap = self.video_pes.buf.len().clamp(4096, 96 * 1024);
            let data = std::mem::replace(&mut self.video_pes.buf, Vec::with_capacity(next_cap));
            out.push(DemuxPacket::Video {
                codec: self.video_codec,
                pts_us: self.video_pes.pts_us,
                dts_us: self.video_pes.dts_us,
                data,
            });
        }
        self.video_pes.active = false;
    }

    #[inline]
    fn emit_audio(&mut self, out: &mut Vec<DemuxPacket>) {
        if self.audio_pes.active && !self.audio_pes.buf.is_empty() {
            if let Some((sr, ch)) = parse_adts_header(&self.audio_pes.buf) {
                self.last_sample_rate = sr;
                self.last_channels = ch;
            }
            let next_cap = self.audio_pes.buf.len().clamp(512, 4096);
            let data = std::mem::replace(&mut self.audio_pes.buf, Vec::with_capacity(next_cap));
            out.push(DemuxPacket::Audio {
                pts_us: self.audio_pes.pts_us,
                sample_rate: self.last_sample_rate,
                channels: self.last_channels,
                data,
            });
        }
        self.audio_pes.active = false;
    }
}

fn decode_ts_33(b: &[u8]) -> Option<u64> {
    if b.len() < 5 {
        return None;
    }
    let p0 = ((b[0] as u64 >> 1) & 0x07) << 30;
    let p1 = (b[1] as u64) << 22;
    let p2 = ((b[2] as u64 >> 1) & 0x7F) << 15;
    let p3 = (b[3] as u64) << 7;
    let p4 = (b[4] as u64 >> 1) & 0x7F;
    Some(p0 | p1 | p2 | p3 | p4)
}

/// Scans for and parses an AAC ADTS 7-byte sync header to extract `(sample_rate, channels)`.
pub fn parse_adts_header(data: &[u8]) -> Option<(u32, u16)> {
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    if data.len() < 7 {
        return None;
    }
    let scan_end = (data.len() - 7).min(32);
    for i in 0..=scan_end {
        if data[i] == 0xFF && (data[i + 1] & 0xF0) == 0xF0 {
            let sr_idx = ((data[i + 2] >> 2) & 0x0F) as usize;
            let Some(&sr) = RATES.get(sr_idx) else {
                continue;
            };
            let ch = (((data[i + 2] & 0x01) << 2) | ((data[i + 3] >> 6) & 0x03)) as u16;
            let channels = match ch {
                0 => 2,
                7 => 8,
                c => c,
            };
            return Some((sr, channels));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adts_48khz_stereo_and_resyncs() {
        // Sync 0xFFF1, profile=LC(01), sr_idx=3(48kHz), ch=2
        let hdr = [0xFF, 0xF1, 0x4C, 0x80, 0x02, 0x00, 0xFC];
        assert_eq!(parse_adts_header(&hdr), Some((48000, 2)));
        // Leading stray bytes before ADTS sync
        let padded = [0x00, 0x12, 0xFF, 0xF1, 0x4C, 0x80, 0x02, 0x00, 0xFC];
        assert_eq!(parse_adts_header(&padded), Some((48000, 2)));
        assert_eq!(parse_adts_header(&[0x00, 0x00]), None);
    }

    #[test]
    fn pts_33bit_wraparound_with_bframes() {
        const WRAP: u64 = 1u64 << 33;
        let mut d = TsDemuxer::new();
        // Start 1 second before 33-bit wraparound
        let t0 = d.pts90k_to_us(WRAP - 90_000);
        assert_eq!(t0, 0);
        // Jump across wrap (+1.5s -> 0.5s after 0)
        let t1 = d.pts90k_to_us(45_000);
        assert_eq!(t1, 1_500_000);
        // Out-of-order B-frame BEFORE wrap (+1.0s -> WRAP - 0, i.e., 0.5s earlier than t1)
        let tb = d.pts90k_to_us(WRAP - 9_000);
        assert_eq!(tb, 900_000);
        // Next frame forward (+2.0s) — must NOT double-wrap!
        let t2 = d.pts90k_to_us(90_000);
        assert_eq!(t2, 2_000_000);
    }

    #[test]
    #[ignore = "requires MOLTO_TEST_TS capture file"]
    fn demuxes_real_twitch_ts_if_present() {
        let path = std::env::var("MOLTO_TEST_TS")
            .expect("set MOLTO_TEST_TS to a real Twitch .ts capture file");
        let bytes = std::fs::read(&path).expect("failed to read MOLTO_TEST_TS file");
        let mut demux = TsDemuxer::new();
        let mut pkts = Vec::new();
        demux.push_bytes(&bytes[..bytes.len().min(512 * 1024)], &mut pkts);
        demux.flush(&mut pkts);
        let vids = pkts
            .iter()
            .filter(|p| matches!(p, DemuxPacket::Video { .. }))
            .count();
        let auds = pkts
            .iter()
            .filter(|p| matches!(p, DemuxPacket::Audio { .. }))
            .count();
        assert!(vids > 10, "expected >10 video frames, got {vids}");
        assert!(auds > 10, "expected >10 audio frames, got {auds}");
    }
}
