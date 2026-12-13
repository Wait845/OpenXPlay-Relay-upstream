// SPDX-FileCopyrightText: 2026 OpenXPlay.org
// SPDX-License-Identifier: AGPL-3.0-only

//! RFC 6184 H.264 depacketizer for UxPlay's `-vrtp` output: single NAL units, STAP-A and FU-A.

/// One picture's NAL units, without start codes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccessUnit {
    pub nals: Vec<Vec<u8>>,
}
impl AccessUnit {
    /// Contains an IDR slice.
    pub fn key(&self) -> bool {
        self.nals.iter().any(|n| n[0] & 31 == 5)
    }
    /// The last SPS and PPS this access unit carries.
    pub fn parameter_sets(&self) -> (Option<&[u8]>, Option<&[u8]>) {
        let last = |t| {
            self.nals
                .iter()
                .rev()
                .find(|n| n[0] & 31 == t)
                .map(Vec::as_slice)
        };
        (last(7), last(8))
    }
    /// Four-byte length-prefixed NAL units for the browser, without parameter sets and access
    /// unit delimiters: those travel in the video format.
    pub fn payload(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in self.nals.iter().filter(|n| !matches!(n[0] & 31, 7..=9)) {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        out
    }
}

/// Reassembles access units by RTP timestamp and marker bit. A sequence gap drops the access
/// unit it falls into: a partial picture would decode into garbage.
#[derive(Default)]
pub struct Depacketizer {
    nals: Vec<Vec<u8>>,
    fragment: Option<Vec<u8>>,
    timestamp: Option<u32>,
    sequence: Option<u16>,
    broken: bool,
    /// Access units dropped for lost or malformed packets.
    pub dropped: u64,
}
impl Depacketizer {
    /// Returns the access units this packet completes (the previous one when its timestamp ends
    /// without a marker, then this one on the marker bit).
    pub fn push(&mut self, packet: &[u8]) -> Vec<AccessUnit> {
        let mut out = Vec::new();
        let Some((sequence, timestamp, marker, payload)) = parse_rtp(packet) else {
            return out;
        };
        let gap = self.sequence.is_some_and(|s| sequence != s.wrapping_add(1));
        self.sequence = Some(sequence);
        if gap {
            self.broken = true;
        }
        if self.timestamp.is_some_and(|t| t != timestamp) {
            out.extend(self.flush());
        }
        // The lost packets may have started this access unit as well.
        self.broken |= gap;
        self.timestamp = Some(timestamp);
        self.payload(payload);
        if marker {
            out.extend(self.flush());
        }
        out
    }
    fn payload(&mut self, p: &[u8]) {
        let Some(&header) = p.first() else {
            return;
        };
        match header & 31 {
            1..=23 => self.nals.push(p.to_vec()),
            24 => {
                let mut rest = &p[1..];
                while rest.len() >= 2 {
                    let n = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                    if n == 0 || rest.len() < 2 + n {
                        self.broken = true;
                        return;
                    }
                    self.nals.push(rest[2..2 + n].to_vec());
                    rest = &rest[2 + n..];
                }
            }
            28 if p.len() > 2 => {
                let fu = p[1];
                if fu & 0x80 != 0 {
                    if self.fragment.is_some() {
                        self.broken = true;
                    }
                    self.fragment = Some(vec![(header & 0xe0) | (fu & 31)]);
                }
                match self.fragment.as_mut() {
                    Some(nal) => nal.extend_from_slice(&p[2..]),
                    None => {
                        self.broken = true;
                        return;
                    }
                }
                if fu & 0x40 != 0 {
                    self.nals.extend(self.fragment.take());
                }
            }
            // STAP-B, MTAP and FU-B never come from rtph264pay.
            _ => self.broken = true,
        }
    }
    fn flush(&mut self) -> Option<AccessUnit> {
        let nals = std::mem::take(&mut self.nals);
        let incomplete = self.fragment.take().is_some();
        let broken = std::mem::take(&mut self.broken) || incomplete;
        self.timestamp = None;
        if nals.is_empty() {
            return None;
        }
        if broken {
            self.dropped += 1;
            return None;
        }
        Some(AccessUnit { nals })
    }
}
/// Sequence number, timestamp, marker and payload of an RTP version 2 packet.
fn parse_rtp(p: &[u8]) -> Option<(u16, u32, bool, &[u8])> {
    if p.len() < 12 || p[0] >> 6 != 2 {
        return None;
    }
    let mut start = 12 + 4 * (p[0] & 15) as usize;
    if p[0] & 0x10 != 0 {
        let words = u16::from_be_bytes([*p.get(start + 2)?, *p.get(start + 3)?]) as usize;
        start += 4 + 4 * words;
    }
    let mut end = p.len();
    if p[0] & 0x20 != 0 {
        end = end.checked_sub(*p.last()? as usize)?;
    }
    let payload = p.get(start..end)?;
    Some((
        u16::from_be_bytes([p[2], p[3]]),
        u32::from_be_bytes([p[4], p[5], p[6], p[7]]),
        p[1] & 0x80 != 0,
        payload,
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    /// An RTP packet as rtph264pay sends it.
    pub(crate) fn packet(sequence: u16, timestamp: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, 96 | if marker { 0x80 } else { 0 }];
        p.extend_from_slice(&sequence.to_be_bytes());
        p.extend_from_slice(&timestamp.to_be_bytes());
        p.extend_from_slice(&0x1234_5678u32.to_be_bytes());
        p.extend_from_slice(payload);
        p
    }
    /// FU-A fragments of `nal`, at most `size` payload bytes each.
    pub(crate) fn fragments(nal: &[u8], size: usize) -> Vec<Vec<u8>> {
        let chunks: Vec<_> = nal[1..].chunks(size).collect();
        chunks
            .iter()
            .enumerate()
            .map(|(i, chunk)| {
                let mut fu = vec![
                    (nal[0] & 0xe0) | 28,
                    (nal[0] & 31)
                        | if i == 0 { 0x80 } else { 0 }
                        | if i + 1 == chunks.len() { 0x40 } else { 0 },
                ];
                fu.extend_from_slice(chunk);
                fu
            })
            .collect()
    }
    pub(crate) fn stap(nals: &[&[u8]]) -> Vec<u8> {
        let mut p = vec![24];
        for nal in nals {
            p.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            p.extend_from_slice(nal);
        }
        p
    }
    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x1f, 0xac];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
    #[test]
    fn single_stap_a_and_fu_a_packets_reassemble_into_access_units() {
        let idr: Vec<u8> = [0x65]
            .into_iter()
            .chain((0..3000).map(|i| i as u8))
            .collect();
        let mut d = Depacketizer::default();
        assert!(d
            .push(&packet(1, 900, false, &stap(&[SPS, PPS])))
            .is_empty());
        let parts = fragments(&idr, 1000);
        assert_eq!(parts.len(), 3);
        let mut out = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            out.extend(d.push(&packet(2 + i as u16, 900, i == 2, part)));
        }
        assert_eq!(out.len(), 1);
        let unit = &out[0];
        assert_eq!(unit.nals, vec![SPS.to_vec(), PPS.to_vec(), idr.clone()]);
        assert!(unit.key());
        assert_eq!(unit.parameter_sets(), (Some(SPS), Some(PPS)));
        let mut expected = (idr.len() as u32).to_be_bytes().to_vec();
        expected.extend_from_slice(&idr);
        assert_eq!(unit.payload(), expected);
        // Two slices of one picture, the second closing it; then a picture without a marker
        // ends when the next timestamp begins.
        let slice = [0x41, 0x9a, 1, 2];
        assert!(d.push(&packet(5, 1800, false, &slice)).is_empty());
        let out = d.push(&packet(6, 1800, true, &slice));
        assert_eq!(out[0].nals.len(), 2);
        assert!(!out[0].key());
        assert!(d.push(&packet(7, 2700, false, &slice)).is_empty());
        let out = d.push(&packet(8, 3600, true, &slice));
        assert_eq!(out.len(), 2);
        assert_eq!(d.dropped, 0);
    }
    #[test]
    fn sequence_gaps_and_broken_fragments_drop_only_their_access_unit() {
        let slice = [0x41, 0x9a, 1, 2];
        let nal: Vec<u8> = [0x41].into_iter().chain(0..100).collect();
        let parts = fragments(&nal, 40);
        let mut d = Depacketizer::default();
        d.push(&packet(10, 100, false, &parts[0]));
        // Packet 11 is lost: the picture at 100 never completes.
        assert!(d.push(&packet(12, 100, true, &parts[2])).is_empty());
        assert_eq!(d.dropped, 1);
        assert_eq!(d.push(&packet(13, 200, true, &slice)).len(), 1);
        // A fragment without its start, then a lost marker packet whose loss shows at the next
        // timestamp: both pictures go, the stream continues afterwards.
        assert!(d.push(&packet(14, 300, true, &parts[1])).is_empty());
        assert!(d.push(&packet(15, 400, false, &slice)).is_empty());
        assert!(d.push(&packet(17, 500, true, &slice)).is_empty());
        assert_eq!(d.dropped, 3);
        assert_eq!(d.push(&packet(18, 600, true, &slice)).len(), 1);
        // Sequence numbers wrap.
        let mut d = Depacketizer::default();
        d.push(&packet(u16::MAX, 700, true, &slice));
        assert_eq!(d.push(&packet(0, 800, true, &slice)).len(), 1);
        assert_eq!(d.dropped, 0);
    }
    #[test]
    fn rtp_headers_with_csrcs_extensions_and_padding_parse() {
        let mut p = packet(1, 5, true, &[]);
        p[0] = 0x80 | 0x20 | 0x10 | 1;
        p.extend_from_slice(&[0; 4]);
        p.extend_from_slice(&[0xbe, 0xde, 0, 1, 9, 9, 9, 9]);
        p.extend_from_slice(&[0x41, 7, 0, 0, 3]);
        let (sequence, timestamp, marker, payload) = parse_rtp(&p).unwrap();
        assert_eq!(
            (sequence, timestamp, marker, payload),
            (1, 5, true, &[0x41, 7][..])
        );
        assert!(parse_rtp(&[0x40; 20]).is_none());
        assert!(parse_rtp(&[0x80; 8]).is_none());
        let mut short = packet(1, 5, true, &[1]);
        short[0] |= 0x20;
        *short.last_mut().unwrap() = 200;
        assert!(parse_rtp(&short).is_none());
    }
}
