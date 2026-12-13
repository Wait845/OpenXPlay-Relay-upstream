// SPDX-FileCopyrightText: 2026 OpenXPlay.org
// SPDX-License-Identifier: AGPL-3.0-only

use super::rtp::tests::{fragments, packet, stap};
use super::*;
use crate::replay_input::clip::tests::{PPS, SPS};
use carplay_airplay::InputEvents;
use std::sync::mpsc::{sync_channel, Receiver};

struct Control;
impl carplay_airplay::SessionControl for Control {
    fn send_touch(&self, _: &[carplay_airplay::AirPlayContact]) -> Result<bool> {
        Ok(true)
    }
}
fn fixture(linger: Duration) -> (Arc<Shared>, Arc<DiPlayInput>, Receiver<Message>) {
    let events = Arc::new(JsonEvents::new(Arc::new(|_| {})));
    let input = Arc::new(DiPlayInput::new(events.clone()));
    let (tx, rx) = sync_channel(4096);
    input.state.lock().unwrap().output = Some(tx);
    let shared = Arc::new(Shared {
        input: input.clone(),
        events,
        state: Mutex::default(),
        linger,
    });
    (shared, input, rx)
}
fn unit(nals: &[&[u8]]) -> rtp::AccessUnit {
    rtp::AccessUnit {
        nals: nals.iter().map(|n| n.to_vec()).collect(),
    }
}
const IDR: &[u8] = &[0x65, 0x88, 0x84, 1, 2, 3];
fn p_frame(n: u8) -> Vec<u8> {
    vec![0x41, 0x9a, n, n, n]
}
fn json(messages: &[Message], kind: &str) -> Vec<serde_json::Value> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::Json(v) if v["type"] == kind => Some(v.clone()),
            _ => None,
        })
        .collect()
}
/// Video payloads with their key-frame flag.
fn video(messages: &[Message]) -> Vec<(bool, Vec<u8>)> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::Binary { header, payload } if header.kind == oxp_wire::Kind::Video => {
                Some((header.flags & oxp_wire::KEYFRAME != 0, payload.clone()))
            }
            _ => None,
        })
        .collect()
}
fn avcc(nal: &[u8]) -> Vec<u8> {
    [&(nal.len() as u32).to_be_bytes()[..], nal].concat()
}

#[test]
fn uxplay_arguments_hand_the_payloader_its_properties_first() {
    let config = MirrorConfig {
        name: "Model Y".into(),
        port: 7300,
    };
    assert_eq!(
        config.arguments(40000, 40001),
        [
            "-n",
            "Model Y",
            "-nh",
            "-p",
            "7300",
            "-vsync",
            "no",
            "-vrtp",
            "config-interval=-1 mtu=32000 ! udpsink host=127.0.0.1 port=40000",
            "-as",
            "audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! udpsink host=127.0.0.1 port=40001",
        ]
    );
    assert!(!config
        .arguments(1, 2)
        .iter()
        .any(|a| a == "-h265" || a == "-d"));
    let settings = crate::settings::Settings::default();
    assert_eq!(MirrorConfig::from_settings(&settings), None);
    let on = crate::settings::Settings {
        air_play_mirror: true,
        ..settings
    };
    assert_eq!(
        MirrorConfig::from_settings(&on),
        Some(MirrorConfig {
            name: "OpenXPlay".into(),
            port: DEFAULT_PORT
        })
    );
    assert_eq!(
        parse_version("UxPlay version 1.74; for help, use option \"-h\""),
        Some((1, 74))
    );
    assert!(parse_version("UxPlay version 1.72.2").is_some_and(|v| v < MINIMUM_VERSION));
    assert_eq!(parse_version("uxplay: not found"), None);
}

#[test]
fn proc_net_tcp_tables_report_only_established_mirror_connections() {
    let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
    let listen = "   0: 00000000:1C84 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1 0000000000000000 100 0 0 10 0\n";
    let other = "   1: 0100007F:1C85 0100007F:D431 01 00000000:00000000 00:00000000 00000000     0        0 2 1 0000000000000000 20 4 30 10 -1\n";
    let mirror6 = "   0: 0000000000000000FFFF00000B01A8C0:1C84 0000000000000000FFFF00000C01A8C0:C350 01 00000000:00000000 00:00000000 00000000     0        0 3 1 0000000000000000 20 4 30 10 -1\n";
    assert!(!established(&format!("{header}{listen}{other}"), 7300));
    assert!(established(&format!("{header}{listen}{other}"), 7301));
    assert!(established(&format!("{header}{mirror6}"), 7300));
    // A header line alone, or a malformed row, is no connection.
    assert!(!established(header, 7300));
    assert!(!established(&format!("{header}garbage\n"), 7300));

    let root = std::env::temp_dir().join(format!(
        "airplay-proc-{}",
        crate::admin::auth::random_hex(8).unwrap()
    ));
    assert_eq!(mirror_established(&root, 7300), None);
    std::fs::create_dir_all(root.join("proc/net")).unwrap();
    std::fs::write(root.join("proc/net/tcp"), format!("{header}{listen}")).unwrap();
    assert_eq!(mirror_established(&root, 7300), Some(false));
    std::fs::write(root.join("proc/net/tcp6"), format!("{header}{mirror6}")).unwrap();
    assert_eq!(mirror_established(&root, 7300), Some(true));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn overlay_starts_on_a_decodable_key_frame_and_declares_its_format_first() {
    let (shared, input, rx) = fixture(LINGER);
    let now = Instant::now();
    // Audio and pictures without an IDR and its parameter sets never take the screen.
    shared.on_pcm(&[0; 64]);
    shared.on_access_unit(unit(&[&p_frame(1)]), now);
    shared.on_access_unit(unit(&[IDR]), now);
    assert!(rx.try_recv().is_err());
    assert!(!input.session_active());

    shared.on_access_unit(unit(&[&[0x09, 0xf0], SPS, PPS, IDR]), now);
    shared.on_access_unit(unit(&[&p_frame(1)]), now);
    let messages: Vec<_> = rx.try_iter().collect();
    let sessions = json(&messages, "session");
    assert_eq!(sessions[0]["session"]["phase"], "CONNECTING");
    assert_eq!(sessions[1]["session"]["phase"], "ACTIVE");
    let formats = json(&messages, "video-format");
    assert_eq!(formats.len(), 1);
    assert_eq!(formats[0]["format"]["codec"], "H264");
    assert_eq!(formats[0]["format"]["codecString"], "avc1.640020");
    assert_eq!(
        (
            &formats[0]["format"]["width"],
            &formats[0]["format"]["height"]
        ),
        (&serde_json::json!(1280), &serde_json::json!(720))
    );
    // The format comes before the first picture; parameter sets and delimiters stay out of it.
    let first_video = messages
        .iter()
        .position(|m| matches!(m, Message::Binary { .. }))
        .unwrap();
    let format_at = messages
        .iter()
        .position(|m| matches!(m, Message::Json(v) if v["type"] == "video-format"))
        .unwrap();
    assert!(format_at < first_video);
    assert_eq!(
        video(&messages),
        [(true, avcc(IDR)), (false, avcc(&p_frame(1)))]
    );
    // Touch and keys are not forwarded to a mirrored iPhone.
    assert!(!input.key(7, true).unwrap());

    // PCM gets one audio format, then plays as is; odd sizes are not PCM frames.
    shared.on_pcm(&[1; 7]);
    shared.on_pcm(&[1; 1920]);
    shared.on_pcm(&[2; 1920]);
    let messages: Vec<_> = rx.try_iter().collect();
    let formats = json(&messages, "audio-format");
    assert_eq!(formats.len(), 1);
    assert_eq!(
        formats[0]["format"],
        serde_json::json!({"role":"MEDIA","codec":"PCM_S16LE","sampleRate":48000,"channels":2})
    );
    let audio: Vec<_> = messages
        .iter()
        .filter_map(|m| match m {
            Message::Binary { header, payload } if header.kind == oxp_wire::Kind::Audio => {
                Some((header.stream, payload.len()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(audio, [(AUDIO_STREAM, 1920), (AUDIO_STREAM, 1920)]);

    // New parameter sets, as after a rotation, declare a new format before their picture.
    let pps: Vec<u8> = [PPS, &[0x80]].concat();
    shared.on_access_unit(unit(&[SPS, &pps, IDR]), now);
    let messages: Vec<_> = rx.try_iter().collect();
    assert_eq!(json(&messages, "video-format").len(), 1);
    assert!(json(&messages, "session").is_empty());
    assert_eq!(video(&messages), [(true, avcc(IDR))]);
}

#[test]
fn key_frame_requests_replay_the_cached_group_of_pictures_in_order() {
    let (shared, input, rx) = fixture(LINGER);
    let now = Instant::now();
    shared.on_access_unit(unit(&[SPS, PPS, IDR]), now);
    for n in 1..=3 {
        shared.on_access_unit(unit(&[&p_frame(n)]), now);
    }
    let live = video(&rx.try_iter().collect::<Vec<_>>());
    assert_eq!(live.len(), 4);
    // The browser's request reaches the overlay's recovery handler through DiPlayInput.
    assert!(input.request_keyframe(0).unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    while shared.state.lock().unwrap().replays == 0 {
        assert!(Instant::now() < deadline, "replay never requested");
        std::thread::sleep(Duration::from_millis(5));
    }
    // A second request during the replay does not restart it.
    shared.request_replay();
    let mut at = Instant::now();
    assert!(shared.pump(at));
    assert!(shared.pump(at), "paced: nothing more is due yet");
    // A live picture arriving mid-replay waits for its turn.
    shared.on_access_unit(unit(&[&p_frame(4)]), at);
    let mut replayed = video(&rx.try_iter().collect::<Vec<_>>());
    assert_eq!(replayed.len(), 1);
    while {
        at += REPLAY_INTERVAL;
        shared.pump(at)
    } {}
    replayed.extend(video(&rx.try_iter().collect::<Vec<_>>()));
    let mut expected = live.clone();
    expected.push((false, avcc(&p_frame(4))));
    assert_eq!(replayed, expected);
    assert_eq!(shared.state.lock().unwrap().replays, 1);
    // Caught up: live pictures go out at once again, presentation times never go back.
    shared.on_access_unit(unit(&[&p_frame(5)]), at);
    let messages: Vec<_> = rx.try_iter().collect();
    assert_eq!(video(&messages), [(false, avcc(&p_frame(5)))]);
    assert!(!shared.pump(at));
    let last = shared.state.lock().unwrap().last_pts;
    shared.on_access_unit(unit(&[&p_frame(6)]), at);
    assert!(shared.state.lock().unwrap().last_pts > last);
}

#[test]
fn group_of_pictures_cache_is_bounded_until_the_next_key_frame() {
    let (shared, _input, rx) = fixture(LINGER);
    let now = Instant::now();
    shared.on_access_unit(unit(&[SPS, PPS, IDR]), now);
    let big: Vec<u8> = [&[0x41u8][..], &vec![7; GOP_LIMIT / 4]].concat();
    for _ in 0..3 {
        shared.on_access_unit(unit(&[&big]), now);
    }
    {
        let m = shared.state.lock().unwrap();
        assert!(m.gop.valid);
        assert!(m.gop.bytes <= GOP_LIMIT);
    }
    shared.on_access_unit(unit(&[&big]), now);
    {
        let m = shared.state.lock().unwrap();
        assert!(!m.gop.valid);
        assert!(m.gop.units.is_empty());
    }
    // Live pictures still play; a request finds nothing to replay.
    shared.on_access_unit(unit(&[&p_frame(1)]), now);
    assert_eq!(video(&rx.try_iter().collect::<Vec<_>>()).len(), 6);
    shared.request_replay();
    assert!(!shared.pump(now));
    assert_eq!(shared.state.lock().unwrap().replays, 0);
    // The next key frame starts a fresh cache.
    shared.on_access_unit(unit(&[IDR]), now);
    let m = shared.state.lock().unwrap();
    assert!(m.gop.valid);
    assert_eq!(m.gop.units.len(), 1);
}

#[test]
fn ending_the_overlay_after_the_linger_gives_the_screen_back_to_carplay() {
    let (shared, input, rx) = fixture(Duration::from_secs(3));
    let carplay = input.begin(Arc::new(Control)).unwrap();
    let start = Instant::now();
    shared.on_access_unit(unit(&[SPS, PPS, IDR]), start);
    shared.on_pcm(&[0; 16]);
    let overlay = shared.state.lock().unwrap().session.unwrap();
    assert_ne!(overlay, carplay);
    shared.watch(Some(true), start + Duration::from_secs(1));
    shared.watch(Some(false), start + Duration::from_secs(3));
    assert_eq!(input.state.lock().unwrap().current, Some(overlay));
    shared.watch(Some(false), start + Duration::from_secs(4));
    assert_eq!(input.state.lock().unwrap().current, Some(carplay));
    assert!(shared.state.lock().unwrap().session.is_none());
    let messages: Vec<_> = rx.try_iter().collect();
    // The overlay's audio and video formats are withdrawn, CarPlay comes back without an
    // ENDED in between.
    assert!(json(&messages, "audio-format")
        .last()
        .is_some_and(|v| v["format"].is_null()));
    let sessions = json(&messages, "session");
    assert!(sessions.iter().all(|v| v["session"]["phase"] != "ENDED"));
    assert_eq!(sessions.last().unwrap()["session"]["phase"], "CONNECTING");
    // An unreadable connection table keeps a session alive only while pictures arrive.
    shared.on_access_unit(unit(&[SPS, PPS, IDR]), start);
    shared.watch(None, start + Duration::from_secs(2));
    assert!(shared.state.lock().unwrap().session.is_some());
    shared.watch(None, start + Duration::from_secs(3));
    assert!(shared.state.lock().unwrap().session.is_none());
}

/// UxPlay's RTP and PCM output, replayed over UDP from the test clip into the receiver threads.
#[test]
fn rtp_from_a_recorded_clip_plays_through_the_receiver_threads() {
    let root = std::env::temp_dir().join(format!(
        "airplay-mirror-{}",
        crate::admin::auth::random_hex(8).unwrap()
    ));
    std::fs::create_dir_all(root.join("proc/net")).unwrap();
    let header = "  sl  local_address rem_address   st\n";
    let table = |state: &str| {
        format!("{header}   0: 0B01A8C0:1C84 0C01A8C0:C350 {state} 00000000:00000000\n")
    };
    std::fs::write(root.join("proc/net/tcp"), table("01")).unwrap();
    let events = Arc::new(JsonEvents::new(Arc::new(|_| {})));
    let input = Arc::new(DiPlayInput::new(events.clone()));
    let (tx, rx) = sync_channel(4096);
    input.state.lock().unwrap().output = Some(tx);
    let config = MirrorConfig {
        name: "test".into(),
        port: 7300,
    };
    let (running, video_port, audio_port) = Running::start(
        config,
        input.clone(),
        events,
        root.clone(),
        false,
        Duration::from_millis(600),
    )
    .unwrap();

    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/replay-h264-high.h264");
    let clip = crate::replay_input::clip::Clip::open(&path).unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut sequence = 0u16;
    let mut send = |timestamp: u32, marker: bool, payload: &[u8]| {
        sender
            .send_to(
                &packet(sequence, timestamp, marker, payload),
                ("127.0.0.1", video_port),
            )
            .unwrap();
        sequence = sequence.wrapping_add(1);
        // Loopback datagrams still need a receiver to keep up.
        std::thread::sleep(Duration::from_micros(200));
    };
    let mut config: Vec<Vec<u8>> = Vec::new();
    let mut expected = Vec::new();
    for (n, u) in clip.units.iter().enumerate() {
        let bytes = clip.read(u).unwrap();
        let nals: Vec<Vec<u8>> = crate::replay_input::clip::nal_units(&bytes)
            .into_iter()
            .map(|(_, p, end)| bytes[p..end].to_vec())
            .collect();
        if u.kind == crate::replay_input::clip::UnitKind::Config {
            config = nals;
            continue;
        }
        let timestamp = 3000 * n as u32;
        // rtph264pay with config-interval=-1: parameter sets in a STAP-A before each IDR.
        if u.key {
            let sets: Vec<&[u8]> = config.iter().map(Vec::as_slice).collect();
            send(timestamp, false, &stap(&sets));
        }
        for (i, nal) in nals.iter().enumerate() {
            let last = i + 1 == nals.len();
            if nal.len() <= 1200 {
                send(timestamp, last, nal);
            } else {
                let parts = fragments(nal, 1200);
                for (j, part) in parts.iter().enumerate() {
                    send(timestamp, last && j + 1 == parts.len(), part);
                }
            }
        }
        let pictures = nals.iter().filter(|n| !matches!(n[0] & 31, 7..=9));
        expected.push((u.key, pictures.flat_map(|n| avcc(n)).collect::<Vec<u8>>()));
    }
    let pcm = UdpSocket::bind("127.0.0.1:0").unwrap();
    pcm.send_to(&[0; 3840], ("127.0.0.1", audio_port)).unwrap();

    let mut messages = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while video(&messages).len() < expected.len() || json(&messages, "audio-format").is_empty() {
        assert!(
            Instant::now() < deadline,
            "only {} pictures",
            video(&messages).len()
        );
        if let Ok(m) = rx.recv_timeout(Duration::from_millis(50)) {
            messages.push(m);
        }
    }
    assert_eq!(video(&messages), expected);
    assert_eq!(json(&messages, "video-format").len(), 1);
    assert_eq!(
        json(&messages, "session")
            .iter()
            .map(|v| v["session"]["phase"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        ["CONNECTING", "ACTIVE"]
    );
    // The iPhone stops mirroring: the session ends after the linger.
    std::fs::write(root.join("proc/net/tcp"), table("0A")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while input.session_active() {
        assert!(Instant::now() < deadline, "overlay never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    running.stop();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn uxplay_output_is_rate_limited_per_window() {
    let mut limit = LineLimit::default();
    let now = Instant::now();
    for _ in 0..LOG_LINES {
        assert_eq!(limit.admit(now), (true, 0));
    }
    assert_eq!(limit.admit(now), (false, 0));
    assert_eq!(limit.admit(now + Duration::from_secs(1)), (false, 0));
    assert_eq!(limit.admit(now + LOG_WINDOW), (true, 2));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let out = lines.clone();
    let events = JsonEvents::new(Arc::new(move |line| out.lock().unwrap().push(line)));
    let text = format!("first\n\n{}\nlast", "x".repeat(2000));
    forward_lines(text.as_bytes(), &Mutex::default(), &events);
    let lines = lines.lock().unwrap();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].contains("UxPlay: first"));
    assert!(lines.iter().all(|l| l.len() < 1300));
    assert!(lines[3].contains("UxPlay: last"));
}
