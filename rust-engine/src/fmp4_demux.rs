/// Zero-dependency pure-Rust streaming ISOBMFF / fMP4 / CMAF demuxer for Twitch VODs.
/// Parses `moov` (`trak`/`mdhd`/`hdlr`/`stsd`/`avcC`/`esds` + `mvex`/`trex`) and paired
/// `moof` + `mdat` fragments incrementally across arbitrary byte chunks, emitting
/// `crate::ts_demux::DemuxPacket` (H.264 Annex-B video + ADTS-framed AAC audio)
/// with shared cross-track timestamp normalization.

use crate::ts_demux::{DemuxPacket, VideoCodec};
use std::collections::HashMap;

const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackKind {
    Video,
    Audio,
    Other,
}

#[derive(Debug, Clone)]
struct TrackInfo {
    track_id: u32,
    kind: TrackKind,
    timescale: u32,
    // Video (H.264 avcC / HEVC hvcC)
    video_codec: Option<VideoCodec>,
    nal_length_size: usize,
    vps: Vec<Vec<u8>>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    sent_config: bool,
    // Audio (AAC esds)
    audio_object_type: u8,
    sampling_freq_index: u8,
    sample_rate: u32,
    channels: u16,
    // mvex/trex fallback defaults
    trex_default_duration: u32,
    trex_default_size: u32,
    trex_default_flags: u32,
}

impl TrackInfo {
    fn new(track_id: u32) -> Self {
        Self {
            track_id,
            kind: TrackKind::Other,
            timescale: 90_000,
            video_codec: None,
            nal_length_size: 4,
            vps: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            sent_config: false,
            audio_object_type: 2, // AAC-LC
            sampling_freq_index: 3, // 48000 Hz
            sample_rate: 48_000,
            channels: 2,
            trex_default_duration: 0,
            trex_default_size: 0,
            trex_default_flags: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingSample {
    track_id: u32,
    /// Offset relative to start of `moof` box (or absolute if base_data_offset used without default-base-is-moof)
    moof_rel_offset: u64,
    size: u32,
    dts_us: i64,
    pts_us: i64,
    is_sync: bool,
}

#[derive(Debug, Clone)]
struct PendingMoof {
    moof_size: u64,
    moof_stream_pos: u64,
    samples: Vec<PendingSample>,
}

pub struct Fmp4Demuxer {
    buf: Vec<u8>,
    stream_pos: u64,
    tracks: HashMap<u32, TrackInfo>,
    trex_defaults: HashMap<u32, (u32, u32, u32)>,
    pending_moof: Option<PendingMoof>,
    base_pts_us: Option<i64>,
}

impl Fmp4Demuxer {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256 * 1024),
            stream_pos: 0,
            tracks: HashMap::new(),
            trex_defaults: HashMap::new(),
            pending_moof: None,
            base_pts_us: None,
        }
    }

    pub fn push<F: FnMut(DemuxPacket)>(&mut self, data: &[u8], mut on_packet: F) {
        let mut tmp = Vec::new();
        self.push_bytes(data, &mut tmp);
        for pkt in tmp {
            on_packet(pkt);
        }
    }

    pub fn push_bytes(&mut self, data: &[u8], out: &mut Vec<DemuxPacket>) {
        if data.is_empty() {
            return;
        }
        self.buf.extend_from_slice(data);
        let mut buf = std::mem::take(&mut self.buf);

        let mut offset = 0usize;
        while buf.len().saturating_sub(offset) >= 8 {
            let rem = &buf[offset..];
            let raw_size = read_u32(rem, 0);
            let box_type: [u8; 4] = [rem[4], rem[5], rem[6], rem[7]];

            let (box_size, header_len): (u64, usize) = if raw_size == 1 {
                if rem.len() < 16 {
                    break;
                }
                let ext = read_u64(rem, 8);
                if ext < 16 {
                    // Malformed box size; skip 1 byte to avoid infinite loop.
                    offset += 1;
                    self.stream_pos = self.stream_pos.saturating_add(1);
                    continue;
                }
                (ext, 16)
            } else if raw_size == 0 {
                // Box extends to EOF; wait for more data unless clearly bogus.
                break;
            } else if (raw_size as usize) < 8 {
                offset += 1;
                self.stream_pos = self.stream_pos.saturating_add(1);
                continue;
            } else {
                (raw_size as u64, 8)
            };

            // Guard against corrupt multi-gigabyte box headers exhausting RAM
            if box_size > 128 * 1024 * 1024 {
                offset += 1;
                self.stream_pos = self.stream_pos.saturating_add(1);
                continue;
            }

            let box_size_usize = box_size as usize;
            if rem.len() < box_size_usize {
                break;
            }

            let box_pos = self.stream_pos;
            let payload = &rem[header_len..box_size_usize];

            match &box_type {
                b"moov" => {
                    self.parse_moov(payload);
                }
                b"moof" => {
                    self.pending_moof = self.parse_moof(payload, box_size, box_pos);
                }
                b"mdat" => {
                    if let Some(moof) = self.pending_moof.take() {
                        self.emit_mdat(&moof, box_pos, header_len as u64, payload, out);
                    }
                }
                _ => {
                    // ftyp, styp, sidx, free, skip, emsg, prft, etc.
                }
            }

            offset += box_size_usize;
            self.stream_pos = self.stream_pos.saturating_add(box_size);
        }

        if offset > 0 {
            buf.drain(..offset);
        }
        self.buf = buf;
    }

    fn parse_moov(&mut self, data: &[u8]) {
        for (btype, payload) in iter_boxes(data) {
            match &btype {
                b"trak" => {
                    if let Some(track) = parse_trak(payload) {
                        self.tracks.insert(track.track_id, track);
                    }
                }
                b"mvex" => {
                    for (mt, mp) in iter_boxes(payload) {
                        if &mt == b"trex" && mp.len() >= 24 {
                            // FullBox: version(1)+flags(3), track_ID(4), default_sample_desc_idx(4),
                            // default_sample_duration(4), default_sample_size(4), default_sample_flags(4)
                            let track_id = read_u32(mp, 4);
                            let def_dur = read_u32(mp, 12);
                            let def_size = read_u32(mp, 16);
                            let def_flags = read_u32(mp, 20);
                            self.trex_defaults
                                .insert(track_id, (def_dur, def_size, def_flags));
                        }
                    }
                }
                _ => {}
            }
        }

        // Apply trex defaults to all parsed tracks
        for (tid, (def_dur, def_size, def_flags)) in &self.trex_defaults {
            if let Some(t) = self.tracks.get_mut(tid) {
                t.trex_default_duration = *def_dur;
                t.trex_default_size = *def_size;
                t.trex_default_flags = *def_flags;
            }
        }
    }

    fn parse_moof(&self, data: &[u8], moof_size: u64, moof_stream_pos: u64) -> Option<PendingMoof> {
        let mut samples = Vec::new();
        for (btype, payload) in iter_boxes(data) {
            if &btype != b"traf" {
                continue;
            }
            self.parse_traf(payload, moof_stream_pos, &mut samples);
        }
        Some(PendingMoof {
            moof_size,
            moof_stream_pos,
            samples,
        })
    }

    fn parse_traf(&self, data: &[u8], moof_stream_pos: u64, out_samples: &mut Vec<PendingSample>) {
        let mut track_id: u32 = 0;
        let mut base_data_offset: Option<u64> = None;
        let mut default_base_is_moof = false;
        let mut default_sample_duration: Option<u32> = None;
        let mut default_sample_size: Option<u32> = None;
        let mut default_sample_flags: Option<u32> = None;
        let mut base_decode_time: u64 = 0;
        let mut truns: Vec<&[u8]> = Vec::new();

        for (btype, payload) in iter_boxes(data) {
            match &btype {
                b"tfhd" => {
                    if payload.len() < 8 {
                        continue;
                    }
                    let flags = ((payload[1] as u32) << 16)
                        | ((payload[2] as u32) << 8)
                        | (payload[3] as u32);
                    track_id = read_u32(payload, 4);
                    let mut pos = 8usize;
                    if (flags & 0x000001) != 0 && pos + 8 <= payload.len() {
                        base_data_offset = Some(read_u64(payload, pos));
                        pos += 8;
                    }
                    if (flags & 0x000002) != 0 && pos + 4 <= payload.len() {
                        pos += 4; // sample_description_index
                    }
                    if (flags & 0x000008) != 0 && pos + 4 <= payload.len() {
                        default_sample_duration = Some(read_u32(payload, pos));
                        pos += 4;
                    }
                    if (flags & 0x000010) != 0 && pos + 4 <= payload.len() {
                        default_sample_size = Some(read_u32(payload, pos));
                        pos += 4;
                    }
                    if (flags & 0x000020) != 0 && pos + 4 <= payload.len() {
                        default_sample_flags = Some(read_u32(payload, pos));
                    }
                    default_base_is_moof = (flags & 0x020000) != 0;
                }
                b"tfdt" => {
                    if payload.len() < 8 {
                        continue;
                    }
                    let version = payload[0];
                    if version == 1 && payload.len() >= 12 {
                        base_decode_time = read_u64(payload, 4);
                    } else if version == 0 && payload.len() >= 8 {
                        base_decode_time = read_u32(payload, 4) as u64;
                    }
                }
                b"trun" => {
                    truns.push(payload);
                }
                _ => {}
            }
        }

        let Some(track) = self.tracks.get(&track_id) else {
            return;
        };
        if track.kind == TrackKind::Other {
            return;
        }

        let timescale = track.timescale.max(1) as u128;
        let def_dur = default_sample_duration.unwrap_or(track.trex_default_duration);
        let def_size = default_sample_size.unwrap_or(track.trex_default_size);
        let def_flags = default_sample_flags.unwrap_or(track.trex_default_flags);

        // Compute base offset relative to start of moof box.
        let traf_base_rel: i64 = if let Some(bdo) = base_data_offset {
            bdo as i64 - moof_stream_pos as i64
        } else if default_base_is_moof {
            0
        } else {
            0
        };

        let mut cur_decode_time: u64 = base_decode_time;
        let mut implicit_rel_offset: i64 = traf_base_rel;

        for trun in truns {
            if trun.len() < 8 {
                continue;
            }
            let version = trun[0];
            let flags = ((trun[1] as u32) << 16) | ((trun[2] as u32) << 8) | (trun[3] as u32);
            let sample_count = read_u32(trun, 4) as usize;
            let mut pos = 8usize;

            let data_offset: Option<i32> = if (flags & 0x000001) != 0 && pos + 4 <= trun.len() {
                let v = read_i32(trun, pos);
                pos += 4;
                Some(v)
            } else {
                None
            };
            let first_sample_flags: Option<u32> =
                if (flags & 0x000004) != 0 && pos + 4 <= trun.len() {
                    let v = read_u32(trun, pos);
                    pos += 4;
                    Some(v)
                } else {
                    None
                };

            let has_dur = (flags & 0x000100) != 0;
            let has_size = (flags & 0x000200) != 0;
            let has_flags = (flags & 0x000400) != 0;
            let has_cto = (flags & 0x000800) != 0;

            let mut cur_rel_offset: i64 = if let Some(d_off) = data_offset {
                traf_base_rel.saturating_add(d_off as i64)
            } else {
                implicit_rel_offset
            };

            for idx in 0..sample_count {
                let dur = if has_dur {
                    if pos + 4 > trun.len() {
                        break;
                    }
                    let v = read_u32(trun, pos);
                    pos += 4;
                    v
                } else {
                    def_dur
                };
                let size = if has_size {
                    if pos + 4 > trun.len() {
                        break;
                    }
                    let v = read_u32(trun, pos);
                    pos += 4;
                    v
                } else {
                    def_size
                };
                let sflags = if has_flags {
                    if pos + 4 > trun.len() {
                        break;
                    }
                    let v = read_u32(trun, pos);
                    pos += 4;
                    v
                } else if idx == 0 {
                    first_sample_flags.unwrap_or(def_flags)
                } else {
                    def_flags
                };
                let cto: i64 = if has_cto {
                    if pos + 4 > trun.len() {
                        break;
                    }
                    let v = if version == 0 {
                        read_u32(trun, pos) as i64
                    } else {
                        read_i32(trun, pos) as i64
                    };
                    pos += 4;
                    v
                } else {
                    0
                };

                let dts_us = ((cur_decode_time as u128 * 1_000_000) / timescale) as i64;
                let pts_ticks = (cur_decode_time as i128) + (cto as i128);
                let pts_us = if pts_ticks >= 0 {
                    ((pts_ticks as u128 * 1_000_000) / timescale) as i64
                } else {
                    -((((pts_ticks.unsigned_abs()) * 1_000_000) / timescale) as i64)
                };

                // ISO 14496-12 sample_is_non_sync_sample bit is bit 16 (0x00010000).
                let is_sync = (sflags & 0x00010000) == 0;

                if cur_rel_offset >= 0 && size > 0 {
                    out_samples.push(PendingSample {
                        track_id,
                        moof_rel_offset: cur_rel_offset as u64,
                        size,
                        dts_us,
                        pts_us,
                        is_sync,
                    });
                }

                cur_decode_time = cur_decode_time.saturating_add(dur as u64);
                cur_rel_offset = cur_rel_offset.saturating_add(size as i64);
            }

            implicit_rel_offset = cur_rel_offset;
        }
    }

    fn emit_mdat(
        &mut self,
        moof: &PendingMoof,
        mdat_stream_pos: u64,
        mdat_header_len: u64,
        mdat_payload: &[u8],
        out: &mut Vec<DemuxPacket>,
    ) {
        if moof.samples.is_empty() {
            return;
        }

        // Establish shared cross-track base_pts_us anchored on the minimum initial timestamp
        // across all tracks in the first fragment so video and audio stay lip-synced.
        if self.base_pts_us.is_none() {
            let min_ts = moof
                .samples
                .iter()
                .map(|s| s.pts_us.min(s.dts_us))
                .min()
                .unwrap_or(0);
            self.base_pts_us = Some(min_ts);
        }
        let base_us = self.base_pts_us.unwrap_or(0);

        // Distance from start of moof box to start of mdat payload bytes.
        let mdat_payload_rel_to_moof = mdat_stream_pos
            .saturating_sub(moof.moof_stream_pos)
            .saturating_add(mdat_header_len);

        // Resolve mdat byte slices in original moof/trun order first (so fallback sequential slicing
        // when trun omits data_offset reads bytes in physical mdat order), then sort by DTS.
        let mut fallback_cursor: usize = 0;
        let mut resolved: Vec<(&PendingSample, usize, usize)> =
            Vec::with_capacity(moof.samples.len());
        for s in &moof.samples {
            let start = if s.moof_rel_offset >= mdat_payload_rel_to_moof {
                (s.moof_rel_offset - mdat_payload_rel_to_moof) as usize
            } else if s.moof_rel_offset >= moof.moof_size + mdat_header_len {
                (s.moof_rel_offset - (moof.moof_size + mdat_header_len)) as usize
            } else {
                let c = fallback_cursor;
                fallback_cursor = fallback_cursor.saturating_add(s.size as usize);
                c
            };
            let end = start.saturating_add(s.size as usize);
            if end <= mdat_payload.len() {
                resolved.push((s, start, end));
            }
        }

        // Order samples chronologically by DTS so downstream queues interleave cleanly.
        resolved.sort_by_key(|(s, _, _)| s.dts_us);

        for (s, start, end) in resolved {
            let sample_bytes = &mdat_payload[start..end];

            let pts_us = s.pts_us.saturating_sub(base_us).max(0);
            let dts_us = s.dts_us.saturating_sub(base_us).max(0);

            let Some(track) = self.tracks.get_mut(&s.track_id) else {
                continue;
            };

            match track.kind {
                TrackKind::Video => {
                    let Some(codec) = track.video_codec else {
                        // Unsupported video codec (e.g. AV1/VP9): skip cleanly rather than mislabeling as H.264.
                        continue;
                    };
                    let annex_b = match codec {
                        VideoCodec::H264 => avcc_to_annex_b(
                            sample_bytes,
                            track.nal_length_size,
                            &track.sps,
                            &track.pps,
                            s.is_sync || !track.sent_config,
                        ),
                        VideoCodec::Hevc => hvcc_to_annex_b(
                            sample_bytes,
                            track.nal_length_size,
                            &track.vps,
                            &track.sps,
                            &track.pps,
                            s.is_sync || !track.sent_config,
                        ),
                    };
                    if !annex_b.is_empty() {
                        track.sent_config = true;
                        out.push(DemuxPacket::Video {
                            codec,
                            pts_us,
                            dts_us,
                            data: annex_b,
                        });
                    }
                }
                TrackKind::Audio => {
                    let adts = wrap_aac_adts(
                        sample_bytes,
                        track.audio_object_type,
                        track.sampling_freq_index,
                        track.channels,
                    );
                    if !adts.is_empty() {
                        out.push(DemuxPacket::Audio {
                            pts_us,
                            sample_rate: track.sample_rate,
                            channels: track.channels,
                            data: adts,
                        });
                    }
                }
                TrackKind::Other => {}
            }
        }
    }
}

fn avcc_to_annex_b(
    sample: &[u8],
    nal_len_size: usize,
    sps_list: &[Vec<u8>],
    pps_list: &[Vec<u8>],
    prepend_config_if_needed: bool,
) -> Vec<u8> {
    let nls = nal_len_size.clamp(1, 4);
    let mut pos = 0usize;
    let mut has_idr = false;
    let mut has_sps = false;
    let mut nal_slices: Vec<&[u8]> = Vec::new();

    while pos + nls <= sample.len() {
        let mut nlen = 0usize;
        for i in 0..nls {
            nlen = (nlen << 8) | (sample[pos + i] as usize);
        }
        pos += nls;
        if nlen == 0 || pos + nlen > sample.len() {
            break;
        }
        let nal = &sample[pos..pos + nlen];
        pos += nlen;
        let nal_type = nal[0] & 0x1F;
        if nal_type == 5 {
            has_idr = true;
        } else if nal_type == 7 {
            has_sps = true;
        }
        nal_slices.push(nal);
    }

    if nal_slices.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(sample.len() + 64);
    if (has_idr || prepend_config_if_needed) && !has_sps {
        for sps in sps_list {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(sps);
        }
        for pps in pps_list {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(pps);
        }
    }
    for nal in nal_slices {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

fn hvcc_to_annex_b(
    sample: &[u8],
    nal_len_size: usize,
    vps_list: &[Vec<u8>],
    sps_list: &[Vec<u8>],
    pps_list: &[Vec<u8>],
    prepend_config_if_needed: bool,
) -> Vec<u8> {
    let nls = nal_len_size.clamp(1, 4);
    let mut pos = 0usize;
    let mut has_irap = false;
    let mut has_sps = false;
    let mut nal_slices: Vec<&[u8]> = Vec::new();

    while pos + nls <= sample.len() {
        let mut nlen = 0usize;
        for i in 0..nls {
            nlen = (nlen << 8) | (sample[pos + i] as usize);
        }
        pos += nls;
        if nlen == 0 || pos + nlen > sample.len() {
            break;
        }
        let nal = &sample[pos..pos + nlen];
        pos += nlen;
        // HEVC 2-byte NAL header: forbidden_zero_bit(1) | nal_unit_type(6) | nuh_layer_id(6) | tid(3)
        let nal_type = (nal[0] >> 1) & 0x3F;
        if (16..=21).contains(&nal_type) {
            has_irap = true;
        } else if nal_type == 33 {
            has_sps = true;
        }
        nal_slices.push(nal);
    }

    if nal_slices.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(sample.len() + 96);
    if (has_irap || prepend_config_if_needed) && !has_sps {
        for vps in vps_list {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(vps);
        }
        for sps in sps_list {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(sps);
        }
        for pps in pps_list {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(pps);
        }
    }
    for nal in nal_slices {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

fn wrap_aac_adts(
    raw_aac: &[u8],
    audio_object_type: u8,
    sampling_freq_index: u8,
    channels: u16,
) -> Vec<u8> {
    if raw_aac.is_empty() {
        return Vec::new();
    }
    // If already ADTS-framed, pass through directly.
    if raw_aac.len() >= 7 && raw_aac[0] == 0xFF && (raw_aac[1] & 0xF0) == 0xF0 {
        return raw_aac.to_vec();
    }
    let frame_len = raw_aac.len() + 7;
    if frame_len > 0x1FFF {
        return Vec::new();
    }
    // ADTS profile field is (audioObjectType - 1), e.g., AAC-LC (2) -> 1.
    let profile = audio_object_type.saturating_sub(1).min(3);
    let freq_idx = sampling_freq_index.min(12);
    let chan_cfg = (channels as u8).min(7);

    let mut out = Vec::with_capacity(frame_len);
    out.push(0xFF);
    out.push(0xF1); // MPEG-4, Layer 0, protection_absent = 1 (no CRC)
    out.push(((profile & 0x03) << 6) | ((freq_idx & 0x0F) << 2) | ((chan_cfg >> 2) & 0x01));
    out.push(((chan_cfg & 0x03) << 6) | (((frame_len >> 11) & 0x03) as u8));
    out.push(((frame_len >> 3) & 0xFF) as u8);
    out.push((((frame_len & 0x07) << 5) as u8) | 0x1F);
    out.push(0xFC);
    out.extend_from_slice(raw_aac);
    out
}

fn parse_trak(data: &[u8]) -> Option<TrackInfo> {
    let mut track_id: u32 = 0;
    let mut mdia_payload: Option<&[u8]> = None;

    for (btype, payload) in iter_boxes(data) {
        match &btype {
            b"tkhd" => {
                if payload.len() >= 20 {
                    let version = payload[0];
                    track_id = if version == 1 && payload.len() >= 24 {
                        read_u32(payload, 20)
                    } else {
                        read_u32(payload, 12)
                    };
                }
            }
            b"mdia" => {
                mdia_payload = Some(payload);
            }
            _ => {}
        }
    }

    if track_id == 0 {
        return None;
    }
    let mut info = TrackInfo::new(track_id);

    if let Some(mdia) = mdia_payload {
        for (btype, payload) in iter_boxes(mdia) {
            match &btype {
                b"mdhd" => {
                    if payload.len() >= 16 {
                        let version = payload[0];
                        let ts = if version == 1 && payload.len() >= 24 {
                            read_u32(payload, 20)
                        } else {
                            read_u32(payload, 12)
                        };
                        if ts > 0 {
                            info.timescale = ts;
                        }
                    }
                }
                b"hdlr" => {
                    if payload.len() >= 12 {
                        let htype = &payload[8..12];
                        if htype == b"vide" {
                            info.kind = TrackKind::Video;
                        } else if htype == b"soun" {
                            info.kind = TrackKind::Audio;
                        }
                    }
                }
                b"minf" => {
                    for (mt, mp) in iter_boxes(payload) {
                        if &mt == b"stbl" {
                            for (st, sp) in iter_boxes(mp) {
                                if &st == b"stsd" {
                                    parse_stsd(sp, &mut info);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Some(info)
}

fn parse_stsd(data: &[u8], info: &mut TrackInfo) {
    // FullBox: version(1)+flags(3)+entry_count(4)
    if data.len() < 8 {
        return;
    }
    for (entry_type, entry_payload) in iter_boxes(&data[8..]) {
        match &entry_type {
            b"avc1" | b"avc3" => {
                info.video_codec = Some(VideoCodec::H264);
                // VisualSampleEntry fixed fields = 78 bytes after 8-byte box header
                if entry_payload.len() > 78 {
                    for (sub_type, sub_payload) in iter_boxes(&entry_payload[78..]) {
                        if &sub_type == b"avcC" {
                            parse_avcc(sub_payload, info);
                        }
                    }
                }
            }
            b"hvc1" | b"hev1" => {
                info.video_codec = Some(VideoCodec::Hevc);
                // VisualSampleEntry fixed fields = 78 bytes after 8-byte box header
                if entry_payload.len() > 78 {
                    for (sub_type, sub_payload) in iter_boxes(&entry_payload[78..]) {
                        if &sub_type == b"hvcC" {
                            parse_hvcc(sub_payload, info);
                        }
                    }
                }
            }
            b"mp4a" => {
                // AudioSampleEntry fixed fields = 28 bytes after 8-byte box header:
                // reserved(6), data_ref_idx(2), reserved(8), channelcount(2), samplesize(2),
                // pre_defined(2), reserved(2), samplerate(4, 16.16 fixed-point)
                if entry_payload.len() >= 28 {
                    let chans = u16::from_be_bytes([entry_payload[16], entry_payload[17]]);
                    let sr = u16::from_be_bytes([entry_payload[24], entry_payload[25]]) as u32;
                    if chans > 0 {
                        info.channels = chans;
                    }
                    if sr > 0 {
                        info.sample_rate = sr;
                        info.sampling_freq_index = sample_rate_to_index(sr);
                    }
                    if entry_payload.len() > 28 {
                        for (sub_type, sub_payload) in iter_boxes(&entry_payload[28..]) {
                            if &sub_type == b"esds" {
                                parse_esds(sub_payload, info);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_avcc(data: &[u8], info: &mut TrackInfo) {
    // configurationVersion(1), AVCProfileIndication(1), profile_compatibility(1),
    // AVCLevelIndication(1), lengthSizeMinusOne(1), numOfSPS(1)
    if data.len() < 7 {
        return;
    }
    info.nal_length_size = ((data[4] & 0x03) as usize) + 1;
    let num_sps = (data[5] & 0x1F) as usize;
    let mut pos = 6usize;
    info.sps.clear();
    info.pps.clear();
    for _ in 0..num_sps {
        if pos + 2 > data.len() {
            return;
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if pos + len > data.len() {
            return;
        }
        info.sps.push(data[pos..pos + len].to_vec());
        pos += len;
    }
    if pos >= data.len() {
        return;
    }
    let num_pps = data[pos] as usize;
    pos += 1;
    for _ in 0..num_pps {
        if pos + 2 > data.len() {
            return;
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if pos + len > data.len() {
            return;
        }
        info.pps.push(data[pos..pos + len].to_vec());
        pos += len;
    }
}

/// Parses ISO/IEC 14496-15 `HEVCDecoderConfigurationRecord` (`hvcC`).
fn parse_hvcc(data: &[u8], info: &mut TrackInfo) {
    // Fixed header is 23 bytes: bytes 0..21 config fields, byte 21 bits [1:0] = lengthSizeMinusOne,
    // byte 22 = numOfArrays.
    if data.len() < 23 {
        return;
    }
    info.nal_length_size = ((data[21] & 0x03) as usize) + 1;
    let num_arrays = data[22] as usize;
    let mut pos = 23usize;
    info.vps.clear();
    info.sps.clear();
    info.pps.clear();
    for _ in 0..num_arrays {
        if pos + 3 > data.len() {
            return;
        }
        let nal_type = data[pos] & 0x3F;
        let num_nalus = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        for _ in 0..num_nalus {
            if pos + 2 > data.len() {
                return;
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if pos + len > data.len() {
                return;
            }
            let nalu = data[pos..pos + len].to_vec();
            pos += len;
            match nal_type {
                32 => info.vps.push(nalu),
                33 => info.sps.push(nalu),
                34 => info.pps.push(nalu),
                _ => {}
            }
        }
    }
}

fn parse_esds(data: &[u8], info: &mut TrackInfo) {
    // FullBox header: version(1)+flags(3)
    if data.len() < 6 {
        return;
    }
    let mut pos = 4usize;
    // Scan descriptors: 0x03 ES_DescrTag -> 0x04 DecoderConfigDescrTag -> 0x05 DecSpecificInfoTag
    while pos < data.len() {
        let tag = data[pos];
        pos += 1;
        let Some((desc_len, next_pos)) = read_esds_len(data, pos) else {
            return;
        };
        pos = next_pos;
        if pos + desc_len > data.len() {
            return;
        }
        match tag {
            0x03 => {
                // ES_ID(2) + flags(1)
                if desc_len < 3 {
                    return;
                }
                let flags = data[pos + 2];
                let mut inner = pos + 3;
                if (flags & 0x80) != 0 {
                    inner += 2; // dependsOn_ES_ID
                }
                if (flags & 0x40) != 0 && inner < pos + desc_len {
                    let url_len = data[inner] as usize;
                    inner += 1 + url_len;
                }
                if (flags & 0x20) != 0 {
                    inner += 2; // OCR_ES_Id
                }
                pos = inner;
            }
            0x04 => {
                // objectTypeIndication(1), streamType(1), bufferSizeDB(3), maxBitrate(4), avgBitrate(4) = 13 bytes
                if desc_len < 13 {
                    return;
                }
                pos += 13;
            }
            0x05 => {
                // AudioSpecificConfig: 5 bits AOT, 4 bits samplingFrequencyIndex, 4 bits channelConfiguration
                if desc_len >= 2 {
                    let b0 = data[pos];
                    let b1 = data[pos + 1];
                    let aot = (b0 >> 3) & 0x1F;
                    let freq_idx = ((b0 & 0x07) << 1) | ((b1 >> 7) & 0x01);
                    let chan_cfg = (b1 >> 3) & 0x0F;
                    if aot > 0 {
                        info.audio_object_type = aot;
                    }
                    if (freq_idx as usize) < SAMPLE_RATES.len() {
                        info.sampling_freq_index = freq_idx;
                        info.sample_rate = SAMPLE_RATES[freq_idx as usize];
                    }
                    if chan_cfg > 0 {
                        info.channels = chan_cfg as u16;
                    }
                }
                return;
            }
            _ => {
                pos += desc_len;
            }
        }
    }
}

fn read_esds_len(data: &[u8], mut pos: usize) -> Option<(usize, usize)> {
    let mut len = 0usize;
    for _ in 0..4 {
        if pos >= data.len() {
            return None;
        }
        let b = data[pos];
        pos += 1;
        len = (len << 7) | ((b & 0x7F) as usize);
        if (b & 0x80) == 0 {
            return Some((len, pos));
        }
    }
    Some((len, pos))
}

fn sample_rate_to_index(sr: u32) -> u8 {
    SAMPLE_RATES
        .iter()
        .position(|&r| r == sr)
        .unwrap_or(3) as u8
}

fn iter_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let raw_size = read_u32(data, pos);
        let btype = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (size, hdr) = if raw_size == 1 {
            if pos + 16 > data.len() {
                break;
            }
            (read_u64(data, pos + 8) as usize, 16usize)
        } else if raw_size == 0 {
            (data.len() - pos, 8usize)
        } else {
            (raw_size as usize, 8usize)
        };
        if size < hdr || pos + size > data.len() {
            break;
        }
        out.push((btype, &data[pos + hdr..pos + size]));
        pos += size;
    }
    out
}

fn read_u32(data: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn read_i32(data: &[u8], off: usize) -> i32 {
    i32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn read_u64(data: &[u8], off: usize) -> u64 {
    u64::from_be_bytes([
        data[off],
        data[off + 1],
        data[off + 2],
        data[off + 3],
        data[off + 4],
        data[off + 5],
        data[off + 6],
        data[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(btype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(btype);
        out.extend_from_slice(payload);
        out
    }

    fn full_box(btype: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(4 + payload.len());
        p.push(version);
        p.push(((flags >> 16) & 0xFF) as u8);
        p.push(((flags >> 8) & 0xFF) as u8);
        p.push((flags & 0xFF) as u8);
        p.extend_from_slice(payload);
        mp4_box(btype, &p)
    }

    fn build_synthetic_init_and_fragment() -> (Vec<u8>, Vec<u8>) {
        // Video track (ID 1, timescale 90000, H.264 avcC with SPS + PPS)
        let sps = vec![0x67, 0x64, 0x00, 0x1F, 0xAC];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB];
        let mut avcc_body = vec![1, 0x64, 0x00, 0x1F, 0xFF, 0xE1];
        avcc_body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc_body.extend_from_slice(&sps);
        avcc_body.push(1);
        avcc_body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        avcc_body.extend_from_slice(&pps);
        let avcc = mp4_box(b"avcC", &avcc_body);
        let mut avc1_body = vec![0u8; 78];
        avc1_body.extend_from_slice(&avcc);
        let avc1 = mp4_box(b"avc1", &avc1_body);
        let mut v_stsd_p = 1u32.to_be_bytes().to_vec();
        v_stsd_p.extend_from_slice(&avc1);
        let v_stsd = full_box(b"stsd", 0, 0, &v_stsd_p);
        let v_stbl = mp4_box(b"stbl", &v_stsd);
        let v_minf = mp4_box(b"minf", &v_stbl);
        let mut v_mdhd_p = vec![0u8; 16];
        v_mdhd_p[8..12].copy_from_slice(&90_000u32.to_be_bytes());
        let v_mdhd = full_box(b"mdhd", 0, 0, &v_mdhd_p);
        let mut v_hdlr_p = vec![0u8; 12];
        v_hdlr_p[4..8].copy_from_slice(b"vide");
        let v_hdlr = full_box(b"hdlr", 0, 0, &v_hdlr_p);
        let mut v_mdia_p = Vec::new();
        v_mdia_p.extend_from_slice(&v_mdhd);
        v_mdia_p.extend_from_slice(&v_hdlr);
        v_mdia_p.extend_from_slice(&v_minf);
        let v_mdia = mp4_box(b"mdia", &v_mdia_p);
        let mut v_tkhd_p = vec![0u8; 20];
        v_tkhd_p[8..12].copy_from_slice(&1u32.to_be_bytes());
        let v_tkhd = full_box(b"tkhd", 0, 3, &v_tkhd_p);
        let mut v_trak_p = Vec::new();
        v_trak_p.extend_from_slice(&v_tkhd);
        v_trak_p.extend_from_slice(&v_mdia);
        let v_trak = mp4_box(b"trak", &v_trak_p);

        // Audio track (ID 2, timescale 48000, AAC-LC 48kHz stereo via esds)
        // AudioSpecificConfig: AOT=2 (00010), freq_idx=3 (0011), chan=2 (0010) -> 0x11 0x90
        let dec_spec = vec![0x05, 0x02, 0x11, 0x90];
        let mut dec_cfg = vec![0x04, (13 + dec_spec.len()) as u8, 0x40, 0x15];
        dec_cfg.extend_from_slice(&[0u8; 11]);
        dec_cfg.extend_from_slice(&dec_spec);
        let mut es_desc = vec![0x03, (3 + dec_cfg.len()) as u8, 0x00, 0x02, 0x00];
        es_desc.extend_from_slice(&dec_cfg);
        let esds = full_box(b"esds", 0, 0, &es_desc);
        let mut mp4a_body = vec![0u8; 28];
        mp4a_body[16..18].copy_from_slice(&2u16.to_be_bytes());
        mp4a_body[24..26].copy_from_slice(&48_000u16.to_be_bytes());
        mp4a_body.extend_from_slice(&esds);
        let mp4a = mp4_box(b"mp4a", &mp4a_body);
        let mut a_stsd_p = 1u32.to_be_bytes().to_vec();
        a_stsd_p.extend_from_slice(&mp4a);
        let a_stsd = full_box(b"stsd", 0, 0, &a_stsd_p);
        let a_stbl = mp4_box(b"stbl", &a_stsd);
        let a_minf = mp4_box(b"minf", &a_stbl);
        let mut a_mdhd_p = vec![0u8; 16];
        a_mdhd_p[8..12].copy_from_slice(&48_000u32.to_be_bytes());
        let a_mdhd = full_box(b"mdhd", 0, 0, &a_mdhd_p);
        let mut a_hdlr_p = vec![0u8; 12];
        a_hdlr_p[4..8].copy_from_slice(b"soun");
        let a_hdlr = full_box(b"hdlr", 0, 0, &a_hdlr_p);
        let mut a_mdia_p = Vec::new();
        a_mdia_p.extend_from_slice(&a_mdhd);
        a_mdia_p.extend_from_slice(&a_hdlr);
        a_mdia_p.extend_from_slice(&a_minf);
        let a_mdia = mp4_box(b"mdia", &a_mdia_p);
        let mut a_tkhd_p = vec![0u8; 20];
        a_tkhd_p[8..12].copy_from_slice(&2u32.to_be_bytes());
        let a_tkhd = full_box(b"tkhd", 0, 3, &a_tkhd_p);
        let mut a_trak_p = Vec::new();
        a_trak_p.extend_from_slice(&a_tkhd);
        a_trak_p.extend_from_slice(&a_mdia);
        let a_trak = mp4_box(b"trak", &a_trak_p);

        // mvex with trex defaults (video default_dur=3000 = 33.33ms, audio default_dur=1024 = 21.33ms)
        let mut v_trex_p = Vec::new();
        v_trex_p.extend_from_slice(&1u32.to_be_bytes());
        v_trex_p.extend_from_slice(&1u32.to_be_bytes());
        v_trex_p.extend_from_slice(&3000u32.to_be_bytes());
        v_trex_p.extend_from_slice(&0u32.to_be_bytes());
        v_trex_p.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // non-sync default
        let v_trex = full_box(b"trex", 0, 0, &v_trex_p);

        let mut a_trex_p = Vec::new();
        a_trex_p.extend_from_slice(&2u32.to_be_bytes());
        a_trex_p.extend_from_slice(&1u32.to_be_bytes());
        a_trex_p.extend_from_slice(&1024u32.to_be_bytes());
        a_trex_p.extend_from_slice(&0u32.to_be_bytes());
        a_trex_p.extend_from_slice(&0u32.to_be_bytes());
        let a_trex = full_box(b"trex", 0, 0, &a_trex_p);

        let mut mvex_p = Vec::new();
        mvex_p.extend_from_slice(&v_trex);
        mvex_p.extend_from_slice(&a_trex);
        let mvex = mp4_box(b"mvex", &mvex_p);

        let mut moov_p = Vec::new();
        moov_p.extend_from_slice(&v_trak);
        moov_p.extend_from_slice(&a_trak);
        moov_p.extend_from_slice(&mvex);
        let moov = mp4_box(b"moov", &moov_p);
        let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso6");

        let mut init = Vec::new();
        init.extend_from_slice(&ftyp);
        init.extend_from_slice(&moov);

        // Fragment: video starts at tfdt = 900_000 (10.0s), audio starts at tfdt = 484_800 (10.1s)
        // Video sample 1: IDR NALU (length-prefixed), Audio sample 1: 4 bytes raw AAC
        let mut v_sample = Vec::new();
        let idr_nal = [0x65u8, 0x88, 0x84, 0x21, 0x43];
        v_sample.extend_from_slice(&(idr_nal.len() as u32).to_be_bytes());
        v_sample.extend_from_slice(&idr_nal);
        let a_sample = vec![0x21u8, 0x10, 0x04, 0x60];

        let mut mdat_body = Vec::new();
        mdat_body.extend_from_slice(&v_sample);
        mdat_body.extend_from_slice(&a_sample);
        let mdat = mp4_box(b"mdat", &mdat_body);

        // Build moof twice to plug exact data_offset = moof_size + 8 (mdat header)
        let build_moof = |v_off: i32, a_off: i32| {
            let mfhd = full_box(b"mfhd", 0, 0, &1u32.to_be_bytes());

            // Video traf: default-base-is-moof (0x020000), relies on trex default duration!
            let v_tfhd = full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
            let v_tfdt = full_box(b"tfdt", 1, 0, &900_000u64.to_be_bytes());
            let mut v_trun_p = Vec::new();
            v_trun_p.extend_from_slice(&1u32.to_be_bytes()); // sample_count=1
            v_trun_p.extend_from_slice(&v_off.to_be_bytes()); // data_offset
            v_trun_p.extend_from_slice(&0u32.to_be_bytes()); // first_sample_flags (sync)
            v_trun_p.extend_from_slice(&(v_sample.len() as u32).to_be_bytes()); // size
            let v_trun = full_box(b"trun", 0, 0x000205, &v_trun_p);
            let mut v_traf_p = Vec::new();
            v_traf_p.extend_from_slice(&v_tfhd);
            v_traf_p.extend_from_slice(&v_tfdt);
            v_traf_p.extend_from_slice(&v_trun);
            let v_traf = mp4_box(b"traf", &v_traf_p);

            // Audio traf: default-base-is-moof (0x020000), tfdt = 484_800 (10.1s)
            let a_tfhd = full_box(b"tfhd", 0, 0x020000, &2u32.to_be_bytes());
            let a_tfdt = full_box(b"tfdt", 1, 0, &484_800u64.to_be_bytes());
            let mut a_trun_p = Vec::new();
            a_trun_p.extend_from_slice(&1u32.to_be_bytes());
            a_trun_p.extend_from_slice(&a_off.to_be_bytes());
            a_trun_p.extend_from_slice(&(a_sample.len() as u32).to_be_bytes());
            let a_trun = full_box(b"trun", 0, 0x000201, &a_trun_p);
            let mut a_traf_p = Vec::new();
            a_traf_p.extend_from_slice(&a_tfhd);
            a_traf_p.extend_from_slice(&a_tfdt);
            a_traf_p.extend_from_slice(&a_trun);
            let a_traf = mp4_box(b"traf", &a_traf_p);

            let mut moof_p = Vec::new();
            moof_p.extend_from_slice(&mfhd);
            moof_p.extend_from_slice(&v_traf);
            moof_p.extend_from_slice(&a_traf);
            mp4_box(b"moof", &moof_p)
        };

        let dummy_moof = build_moof(0, 0);
        let v_off = (dummy_moof.len() + 8) as i32;
        let a_off = v_off + (v_sample.len() as i32);
        let moof = build_moof(v_off, a_off);

        let mut frag = Vec::new();
        frag.extend_from_slice(&moof);
        frag.extend_from_slice(&mdat);
        (init, frag)
    }

    #[test]
    fn fmp4_demux_emits_annex_b_adts_and_shared_cross_track_timestamps() {
        let (init, frag) = build_synthetic_init_and_fragment();
        let mut demux = Fmp4Demuxer::new();
        let mut pkts = Vec::new();
        demux.push_bytes(&init, &mut pkts);
        assert!(pkts.is_empty());
        demux.push_bytes(&frag, &mut pkts);
        assert_eq!(pkts.len(), 2);

        match &pkts[0] {
            DemuxPacket::Video {
                codec,
                pts_us,
                dts_us,
                data,
            } => {
                assert_eq!(*codec, VideoCodec::H264);
                assert_eq!(*pts_us, 0);
                assert_eq!(*dts_us, 0);
                // Should contain Annex-B SPS (0x67), PPS (0x68), and IDR (0x65)
                assert!(data.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]));
                assert!(data.windows(5).any(|w| w == [0, 0, 0, 1, 0x68]));
                assert!(data.windows(5).any(|w| w == [0, 0, 0, 1, 0x65]));
            }
            other => panic!("Expected video packet first, got {other:?}"),
        }

        match &pkts[1] {
            DemuxPacket::Audio {
                pts_us,
                sample_rate,
                channels,
                data,
            } => {
                // Audio tfdt was 10.1s while video tfdt was 10.0s -> relative offset MUST be 100_000 us!
                assert_eq!(*pts_us, 100_000);
                assert_eq!(*sample_rate, 48_000);
                assert_eq!(*channels, 2);
                assert_eq!(data.len(), 7 + 4);
                assert_eq!(data[0], 0xFF);
                assert_eq!(data[1], 0xF1);
            }
            other => panic!("Expected audio packet second, got {other:?}"),
        }
    }

    #[test]
    fn fmp4_demux_handles_arbitrary_small_chunk_boundaries() {
        let (init, frag) = build_synthetic_init_and_fragment();
        let mut combined = Vec::new();
        combined.extend_from_slice(&init);
        combined.extend_from_slice(&frag);

        let mut demux = Fmp4Demuxer::new();
        let mut pkts = Vec::new();
        for chunk in combined.chunks(7) {
            demux.push_bytes(chunk, &mut pkts);
        }
        assert_eq!(pkts.len(), 2);
        assert!(matches!(pkts[0], DemuxPacket::Video { pts_us: 0, .. }));
        assert!(matches!(
            pkts[1],
            DemuxPacket::Audio {
                pts_us: 100_000,
                ..
            }
        ));
    }

    #[test]
    fn fmp4_demux_survives_malformed_boxes_without_panicking() {
        let mut demux = Fmp4Demuxer::new();
        let mut pkts = Vec::new();
        demux.push_bytes(&[0, 0, 0, 3, b'b', b'a', b'd', b'!'], &mut pkts);
        demux.push_bytes(&[0xFF, 0xFF, 0xFF, 0xFF, b'x', b'x', b'x', b'x'], &mut pkts);
        assert!(pkts.is_empty());
    }

}
