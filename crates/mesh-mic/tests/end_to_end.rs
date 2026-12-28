use lock_common::mic_status::{now_unix_secs, read_at, MicState};
use mesh_mic::dsp::generate_sine_frame;
use mesh_mic::frame::{
    decode_rtp_pcm16, encode_rtp_pcm16, ssrc_for_id, RtpHeader, FRAME_SAMPLES, PT_PCM16_16K_LE,
};
use mesh_mic::hub::{HubConfig, HubHandle};
use mesh_mic::protocol::{call_socket, ControlRequest, FocusNotice, HelloPacket};
use mesh_mic::router::{RouterConfig, SourceKind};
use mesh_mic::stt::SttBackend;
use mesh_mic::wake::WakeConfig;
use mesh_mic::wyoming::{read_event, write_event};
use serde_json::json;
use std::io::{BufReader, ErrorKind};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mesh-mic-e2e-{name}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn drain_latest_notice(sock: &UdpSocket, latest: &mut Option<FocusNotice>) {
    let mut buf = [0u8; 1024];
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Ok(notice) = serde_json::from_slice::<FocusNotice>(&buf[..n]) {
                    *latest = Some(notice);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn drain_rtp_out(sock: &UdpSocket) -> (usize, bool) {
    let mut buf = [0u8; 2048];
    let mut count = 0usize;
    let mut non_silent = false;
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some((_hdr, frame)) = decode_rtp_pcm16(&buf[..n]) {
                    count += 1;
                    if frame.iter().any(|&s| s.abs() > 200) {
                        non_silent = true;
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
    (count, non_silent)
}

fn send_hello(sock: &UdpSocket, hub: SocketAddr, id: &str, room: &str, kind: SourceKind) -> u32 {
    let ssrc = ssrc_for_id(id);
    let port = sock.local_addr().unwrap().port();
    let pkt = serde_json::to_vec(&HelloPacket {
        hello: true,
        id: id.into(),
        room: room.into(),
        kind,
        ssrc,
        notify_port: Some(port),
    })
    .unwrap();
    sock.send_to(&pkt, hub).unwrap();
    ssrc
}

fn send_tone(
    sock: &UdpSocket,
    hub: SocketAddr,
    ssrc: u32,
    seq: &mut u16,
    phase: &mut f32,
    freq: f32,
    gain_db: f32,
) {
    let frame = generate_sine_frame(freq, gain_db, phase);
    let mut pkt = Vec::new();
    encode_rtp_pcm16(
        RtpHeader {
            pt: PT_PCM16_16K_LE,
            seq: *seq,
            timestamp: u32::from(*seq) * FRAME_SAMPLES as u32,
            ssrc,
        },
        &frame,
        false,
        &mut pkt,
    );
    sock.send_to(&pkt, hub).unwrap();
    *seq = seq.wrapping_add(1);
}

fn wait_for_status(ctrl: &Path, expected_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(val) = call_socket(ctrl, &ControlRequest::Status) {
            let found = val
                .get("sources")
                .and_then(|s| s.as_array())
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|s| s.get("id").and_then(|v| v.as_str()) == Some(expected_id))
                });
            if found {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {expected_id} registration");
}

#[test]
fn rtp_room_handoff_headset_priority_and_locker_state() {
    let dir = TestDir::new("rtp");
    let ctrl_sock = dir.path("ctrl.sock");
    let state_file = dir.path("mic.state");

    let out_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    out_rx.set_nonblocking(true).unwrap();
    let out_addr = out_rx.local_addr().unwrap();

    let hub = HubHandle::spawn(HubConfig {
        rtp_bind: "127.0.0.1:0".into(),
        wyoming_bind: None,
        control_socket: ctrl_sock.clone(),
        rtp_out: Some(out_addr.to_string()),
        rtp_out_rate: 16_000,
        pcm_out: None,
        state_file: Some(state_file.clone()),
        local_device: None,
        wake_wyoming: None,
        wake_model: None,
        wake_gate: WakeConfig::default(),
        gate_rtp_on_wake: false,
        stt_backend: None,
        utterance_dir: None,
        transcript_out: None,
        router: RouterConfig {
            switch_hold_frames: 6, // 120 ms for fast deterministic test
            ..RouterConfig::default()
        },
    })
    .unwrap();

    let office_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    office_sock.set_nonblocking(true).unwrap();
    let kitchen_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    kitchen_sock.set_nonblocking(true).unwrap();
    let hs_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    hs_sock.set_nonblocking(true).unwrap();

    let office_ssrc = send_hello(
        &office_sock,
        hub.rtp_addr,
        "office-esp32",
        "office",
        SourceKind::Array,
    );
    let kitchen_ssrc = send_hello(
        &kitchen_sock,
        hub.rtp_addr,
        "kitchen-esp32",
        "kitchen",
        SourceKind::Array,
    );
    let hs_ssrc = send_hello(
        &hs_sock,
        hub.rtp_addr,
        "bt-headset",
        "mobile",
        SourceKind::Headset,
    );

    wait_for_status(&ctrl_sock, "office-esp32");
    wait_for_status(&ctrl_sock, "kitchen-esp32");
    wait_for_status(&ctrl_sock, "bt-headset");

    let (mut seq_o, mut seq_k, mut seq_h) = (1u16, 1u16, 1u16);
    let (mut ph_o, mut ph_k, mut ph_h) = (0.0f32, 0.0f32, 0.0f32);

    // 1. Off by default: sending audio before enable produces silence and MicState::Off.
    for _ in 0..8 {
        send_tone(
            &office_sock,
            hub.rtp_addr,
            office_ssrc,
            &mut seq_o,
            &mut ph_o,
            600.0,
            -14.0,
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let (_, non_silent_off) = drain_rtp_out(&out_rx);
    assert!(!non_silent_off, "audio must not leak before enable");
    assert_eq!(
        read_at(&state_file, now_unix_secs(), 10).state,
        MicState::Off
    );

    // 2. Enable office + kitchen: office is louder -> office InUse, kitchen Armed.
    call_socket(
        &ctrl_sock,
        &ControlRequest::Enable {
            targets: vec!["office".into(), "kitchen".into()],
        },
    )
    .unwrap();

    let mut office_notice = None;
    let mut kitchen_notice = None;
    let mut got_office_active = false;
    let mut got_non_silent = false;
    for _ in 0..25 {
        send_tone(
            &office_sock,
            hub.rtp_addr,
            office_ssrc,
            &mut seq_o,
            &mut ph_o,
            600.0,
            -14.0,
        );
        send_tone(
            &kitchen_sock,
            hub.rtp_addr,
            kitchen_ssrc,
            &mut seq_k,
            &mut ph_k,
            500.0,
            -28.0,
        );
        std::thread::sleep(Duration::from_millis(20));
        drain_latest_notice(&office_sock, &mut office_notice);
        drain_latest_notice(&kitchen_sock, &mut kitchen_notice);
        let (_, ns) = drain_rtp_out(&out_rx);
        got_non_silent |= ns;
        if office_notice.as_ref().is_some_and(|n| n.armed && n.in_use)
            && kitchen_notice
                .as_ref()
                .is_some_and(|n| n.armed && !n.in_use)
            && read_at(&state_file, now_unix_secs(), 10).label.as_deref() == Some("office-esp32")
        {
            got_office_active = true;
            break;
        }
    }
    assert!(got_office_active, "office should become in_use and kitchen armed: office={office_notice:?} kitchen={kitchen_notice:?}");
    assert!(
        got_non_silent,
        "expected non-silent RTP frames on --rtp-out"
    );
    let st = read_at(&state_file, now_unix_secs(), 10);
    assert_eq!(st.state, MicState::InUse);
    assert_eq!(st.label.as_deref(), Some("office-esp32"));

    // 3. Kitchen becomes louder by > 8 dB -> handoff shifts InUse from office to kitchen.
    let mut handoff_ok = false;
    for _ in 0..35 {
        send_tone(
            &office_sock,
            hub.rtp_addr,
            office_ssrc,
            &mut seq_o,
            &mut ph_o,
            600.0,
            -24.0,
        );
        send_tone(
            &kitchen_sock,
            hub.rtp_addr,
            kitchen_ssrc,
            &mut seq_k,
            &mut ph_k,
            500.0,
            -10.0,
        );
        std::thread::sleep(Duration::from_millis(20));
        drain_latest_notice(&office_sock, &mut office_notice);
        drain_latest_notice(&kitchen_sock, &mut kitchen_notice);
        if kitchen_notice.as_ref().is_some_and(|n| n.in_use)
            && office_notice.as_ref().is_some_and(|n| n.armed && !n.in_use)
            && read_at(&state_file, now_unix_secs(), 10).label.as_deref() == Some("kitchen-esp32")
        {
            handoff_ok = true;
            break;
        }
    }
    assert!(
        handoff_ok,
        "expected handoff to kitchen: office={office_notice:?} kitchen={kitchen_notice:?}"
    );
    assert_eq!(
        read_at(&state_file, now_unix_secs(), 10).label.as_deref(),
        Some("kitchen-esp32")
    );

    // 4. Enable headset -> headset preempts kitchen immediately; disable headset -> falls back to kitchen.
    call_socket(
        &ctrl_sock,
        &ControlRequest::Enable {
            targets: vec!["bt-headset".into()],
        },
    )
    .unwrap();
    let mut hs_notice = None;
    let mut headset_won = false;
    for _ in 0..25 {
        send_tone(
            &kitchen_sock,
            hub.rtp_addr,
            kitchen_ssrc,
            &mut seq_k,
            &mut ph_k,
            500.0,
            -10.0,
        );
        send_tone(
            &hs_sock,
            hub.rtp_addr,
            hs_ssrc,
            &mut seq_h,
            &mut ph_h,
            700.0,
            -24.0,
        );
        std::thread::sleep(Duration::from_millis(20));
        drain_latest_notice(&hs_sock, &mut hs_notice);
        drain_latest_notice(&kitchen_sock, &mut kitchen_notice);
        if hs_notice.as_ref().is_some_and(|n| n.in_use)
            && kitchen_notice
                .as_ref()
                .is_some_and(|n| n.armed && !n.in_use)
            && read_at(&state_file, now_unix_secs(), 10).label.as_deref() == Some("bt-headset")
        {
            headset_won = true;
            break;
        }
    }
    assert!(
        headset_won,
        "headset should preempt room mic: hs={hs_notice:?} kitchen={kitchen_notice:?}"
    );
    assert_eq!(
        read_at(&state_file, now_unix_secs(), 10).label.as_deref(),
        Some("bt-headset")
    );

    call_socket(
        &ctrl_sock,
        &ControlRequest::Disable {
            targets: vec!["bt-headset".into()],
        },
    )
    .unwrap();
    let mut fallback_ok = false;
    for _ in 0..25 {
        send_tone(
            &kitchen_sock,
            hub.rtp_addr,
            kitchen_ssrc,
            &mut seq_k,
            &mut ph_k,
            500.0,
            -10.0,
        );
        std::thread::sleep(Duration::from_millis(20));
        drain_latest_notice(&hs_sock, &mut hs_notice);
        drain_latest_notice(&kitchen_sock, &mut kitchen_notice);
        if hs_notice.as_ref().is_some_and(|n| !n.armed && !n.in_use)
            && kitchen_notice.as_ref().is_some_and(|n| n.in_use)
        {
            fallback_ok = true;
            break;
        }
    }
    assert!(
        fallback_ok,
        "should fall back to kitchen when headset disabled"
    );

    hub.stop();
}

#[test]
fn wyoming_tcp_ingest_obeys_arming_and_routes_audio() {
    let dir = TestDir::new("wyoming");
    let ctrl_sock = dir.path("ctrl.sock");
    let state_file = dir.path("mic.state");

    let out_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    out_rx.set_nonblocking(true).unwrap();

    let hub = HubHandle::spawn(HubConfig {
        rtp_bind: "127.0.0.1:0".into(),
        wyoming_bind: Some("127.0.0.1:0".into()),
        control_socket: ctrl_sock.clone(),
        rtp_out: Some(out_rx.local_addr().unwrap().to_string()),
        rtp_out_rate: 16_000,
        pcm_out: None,
        state_file: Some(state_file.clone()),
        local_device: None,
        wake_wyoming: None,
        wake_model: None,
        wake_gate: WakeConfig::default(),
        gate_rtp_on_wake: false,
        stt_backend: None,
        utterance_dir: None,
        transcript_out: None,
        router: RouterConfig::default(),
    })
    .unwrap();

    let wyoming_addr = hub.wyoming_addr.unwrap();
    let mut stream = TcpStream::connect(wyoming_addr).unwrap();
    write_event(&mut stream, "ping", None, &[]).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let pong = read_event(&mut reader).unwrap().unwrap();
    assert_eq!(pong.event_type, "pong");

    write_event(
        &mut stream,
        "audio-start",
        Some(&json!({"rate": 16000, "width": 2, "channels": 1, "name": "wyoming-sat", "room": "den"})),
        &[],
    )
    .unwrap();
    wait_for_status(&ctrl_sock, "wyoming-sat");

    let mut phase = 0.0f32;
    let send_wyoming_chunk = |stream: &mut TcpStream, phase: &mut f32| {
        let frame = generate_sine_frame(600.0, -14.0, phase);
        let mut bytes = Vec::with_capacity(FRAME_SAMPLES * 2);
        for s in frame {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        write_event(
            stream,
            "audio-chunk",
            Some(&json!({"rate": 16000, "width": 2, "channels": 1})),
            &bytes,
        )
        .unwrap();
    };

    // Disarmed by default -> silent output & Off state.
    for _ in 0..5 {
        send_wyoming_chunk(&mut stream, &mut phase);
        std::thread::sleep(Duration::from_millis(20));
    }
    let (_, non_silent_before) = drain_rtp_out(&out_rx);
    assert!(!non_silent_before);
    assert_eq!(
        read_at(&state_file, now_unix_secs(), 10).state,
        MicState::Off
    );

    // Enable wyoming-sat -> active in_use + non-silent RTP output.
    call_socket(
        &ctrl_sock,
        &ControlRequest::Enable {
            targets: vec!["wyoming-sat".into()],
        },
    )
    .unwrap();

    let mut active = false;
    let mut non_silent_after = false;
    for _ in 0..20 {
        send_wyoming_chunk(&mut stream, &mut phase);
        std::thread::sleep(Duration::from_millis(20));
        let (_, ns) = drain_rtp_out(&out_rx);
        non_silent_after |= ns;
        let st = read_at(&state_file, now_unix_secs(), 10);
        if st.state == MicState::InUse && st.label.as_deref() == Some("wyoming-sat") {
            active = true;
            break;
        }
    }
    assert!(active, "wyoming-sat should become InUse after enable");
    assert!(
        non_silent_after,
        "expected routed Wyoming audio on --rtp-out"
    );

    drop(stream);
    hub.stop();
}

#[test]
fn wake_word_triggers_utterance_and_wyoming_asr_transcript() {
    let dir = TestDir::new("wake-stt");
    let ctrl_sock = dir.path("ctrl.sock");
    let state_file = dir.path("mic.state");
    let transcript_out = dir.path("transcripts.jsonl");

    // Mock Wyoming wake-word server: fires `detection` after 3 non-silent `audio-chunk`s.
    let wake_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let wake_addr = wake_listener.local_addr().unwrap();
    let wake_srv = std::thread::spawn(move || {
        let (mut stream, _) = wake_listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut speech_chunks = 0usize;
        let mut fired = false;
        while let Ok(Some(ev)) = read_event(&mut reader) {
            if ev.event_type == "audio-chunk" {
                let non_silent = ev
                    .payload
                    .chunks_exact(2)
                    .any(|p| i16::from_le_bytes([p[0], p[1]]).abs() > 300);
                if non_silent {
                    speech_chunks += 1;
                    if speech_chunks == 3 && !fired {
                        fired = true;
                        write_event(
                            &mut stream,
                            "detection",
                            Some(&json!({ "name": "hey_jarvis" })),
                            &[],
                        )
                        .unwrap();
                    }
                }
            }
        }
    });

    // Mock Wyoming ASR server: accepts utterance chunks and returns a transcript.
    let asr_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let asr_addr = asr_listener.local_addr().unwrap();
    let asr_srv = std::thread::spawn(move || {
        let (mut stream, _) = asr_listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut pcm_bytes = 0usize;
        while let Ok(Some(ev)) = read_event(&mut reader) {
            match ev.event_type.as_str() {
                "audio-chunk" => pcm_bytes += ev.payload.len(),
                "audio-stop" => break,
                _ => {}
            }
        }
        assert!(pcm_bytes >= FRAME_SAMPLES * 2);
        write_event(
            &mut stream,
            "transcript",
            Some(&json!({ "text": "hello from office" })),
            &[],
        )
        .unwrap();
    });

    let out_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    out_rx.set_nonblocking(true).unwrap();

    let hub = HubHandle::spawn(HubConfig {
        rtp_bind: "127.0.0.1:0".into(),
        wyoming_bind: None,
        control_socket: ctrl_sock.clone(),
        rtp_out: Some(out_rx.local_addr().unwrap().to_string()),
        rtp_out_rate: 16_000,
        pcm_out: None,
        state_file: Some(state_file.clone()),
        local_device: None,
        wake_wyoming: Some(wake_addr.to_string()),
        wake_model: Some("hey_jarvis".into()),
        wake_gate: WakeConfig {
            silence_ms: 160,
            no_speech_timeout_ms: 800,
            max_utterance_ms: 4000,
            preroll_frames: 4,
        },
        gate_rtp_on_wake: true,
        stt_backend: Some(SttBackend::Wyoming {
            addr: asr_addr.to_string(),
            language: Some("en".into()),
        }),
        utterance_dir: None,
        transcript_out: Some(transcript_out.clone()),
        router: RouterConfig::default(),
    })
    .unwrap();

    let office_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    office_sock.set_nonblocking(true).unwrap();
    let office_ssrc = send_hello(
        &office_sock,
        hub.rtp_addr,
        "office-esp32",
        "office",
        SourceKind::Array,
    );
    wait_for_status(&ctrl_sock, "office-esp32");
    call_socket(
        &ctrl_sock,
        &ControlRequest::Enable {
            targets: vec!["office".into()],
        },
    )
    .unwrap();

    let mut seq = 1u16;
    let mut phase = 0.0f32;
    let mut saw_in_use = false;

    // Stream speech to trigger wake word + capture utterance.
    for _ in 0..25 {
        send_tone(
            &office_sock,
            hub.rtp_addr,
            office_ssrc,
            &mut seq,
            &mut phase,
            600.0,
            -14.0,
        );
        std::thread::sleep(Duration::from_millis(20));
        if read_at(&state_file, now_unix_secs(), 10).state == MicState::InUse {
            saw_in_use = true;
            break;
        }
    }
    assert!(
        saw_in_use,
        "locker state should transition to InUse on wake detection"
    );

    // Continue a few speech frames, then send silence to end utterance.
    for _ in 0..4 {
        send_tone(
            &office_sock,
            hub.rtp_addr,
            office_ssrc,
            &mut seq,
            &mut phase,
            600.0,
            -14.0,
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    for _ in 0..16 {
        let silence = [0i16; FRAME_SAMPLES];
        let mut pkt = Vec::new();
        encode_rtp_pcm16(
            RtpHeader {
                pt: PT_PCM16_16K_LE,
                seq,
                timestamp: u32::from(seq) * FRAME_SAMPLES as u32,
                ssrc: office_ssrc,
            },
            &silence,
            false,
            &mut pkt,
        );
        office_sock.send_to(&pkt, hub.rtp_addr).unwrap();
        seq = seq.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(20));
    }

    // Wait for ASR transcript to land in JSONL + status.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_transcript = false;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&transcript_out) {
            if text.contains("hello from office") {
                got_transcript = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        got_transcript,
        "expected ASR transcript from wake-triggered utterance"
    );

    let status = call_socket(&ctrl_sock, &ControlRequest::Status).unwrap();
    assert_eq!(
        status["last_transcript"]["text"].as_str(),
        Some("hello from office")
    );

    hub.stop();
    let _ = wake_srv.join();
    let _ = asr_srv.join();
}
