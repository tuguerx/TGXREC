#![windows_subsystem = "windows"]
use global_hotkey::{hotkey::HotKey, GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use serde_json::{json, Value};
use std::{collections::VecDeque, fs, io::Write, os::windows::process::CommandExt, path::PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{atomic::{AtomicBool, Ordering::Relaxed}, Arc, Mutex};
use std::{thread, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use tao::{dpi::LogicalSize, event::{Event, WindowEvent}, event_loop::{ControlFlow, EventLoopBuilder}, window::WindowBuilder};
use wasapi::*;
use windows_sys::Win32::{Foundation::*, System::Threading::*, UI::WindowsAndMessaging::*};
use wry::WebViewBuilder;

const NO_WINDOW: u32 = 0x0800_0000;
const FFMPEG: &[u8] = include_bytes!("../ffmpeg.exe");
type Queue = Arc<Mutex<VecDeque<u8>>>;
struct Win { hwnd: u64, pid: u32, title: String, exe: String }
struct Rec { child: Child, stop: Arc<AtomicBool> }

unsafe extern "system" fn each(h: HWND, p: LPARAM) -> BOOL {
    let list = &mut *(p as *mut Vec<Win>);
    let mut t = [0u16; 256];
    let n = GetWindowTextW(h, t.as_mut_ptr(), 256);
    let mut pid = 0;
    GetWindowThreadProcessId(h, &mut pid);
    if IsWindowVisible(h) == 0 || n == 0 || pid == std::process::id() { return 1; }
    let pr = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if !pr.is_null() {
        let (mut b, mut len) = ([0u16; 520], 520u32);
        if QueryFullProcessImageNameW(pr, 0, b.as_mut_ptr(), &mut len) != 0 {
            let path = String::from_utf16_lossy(&b[..len as usize]);
            let exe = path.rsplit('\\').next().unwrap_or("").to_string();
            list.push(Win { hwnd: h as usize as u64, pid, title: String::from_utf16_lossy(&t[..n as usize]), exe });
        }
        CloseHandle(pr);
    }
    1
}
fn windows() -> Vec<Win> {
    let mut v: Vec<Win> = Vec::new();
    unsafe { EnumWindows(Some(each), &mut v as *mut _ as LPARAM) };
    v
}

/// Captura un proceso (y sus hijos) o, con None, el micrófono.
fn capture(pid: Option<u32>, q: Queue, stop: Arc<AtomicBool>) -> Result<(), Box<dyn std::error::Error>> {
    let _ = initialize_mta();
    let fmt = WaveFormat::new(32, 32, &SampleType::Float, 48000, 2, None);
    let mut client = match pid {
        Some(p) => AudioClient::new_application_loopback_client(p, true)?,
        None => get_default_device(&Direction::Capture)?.get_iaudioclient()?,
    };
    client.initialize_client(&fmt, &Direction::Capture, &StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 })?;
    let event = client.set_get_eventhandle()?;
    let cap = client.get_audiocaptureclient()?;
    client.start_stream()?;
    while !stop.load(Relaxed) {
        let _ = event.wait_for_event(100);
        while cap.get_next_packet_size()?.unwrap_or(0) > 0 {
            let mut d = q.lock().unwrap();
            cap.read_from_device_to_deque(&mut d)?;
            let extra = d.len().saturating_sub(96_000); // máx. 250 ms
            d.drain(..extra - extra % 8);
        }
    }
    Ok(())
}

/// Mezcla al ritmo del reloj y rellena con silencio lo que falte.
fn mix(mut out: impl Write, queues: Vec<Queue>, stop: Arc<AtomicBool>) {
    let (start, mut sent) = (Instant::now(), 0u64);
    while !stop.load(Relaxed) {
        thread::sleep(Duration::from_millis(10));
        let due = (start.elapsed().saturating_sub(Duration::from_millis(40)).as_secs_f64() * 48000.0) as u64;
        let mut buf = vec![0f32; due.saturating_sub(sent) as usize * 2];
        for q in &queues {
            let mut q = q.lock().unwrap();
            for s in buf.iter_mut() {
                if q.len() < 4 { break; }
                let b: Vec<u8> = q.drain(..4).collect();
                *s += f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
        }
        let bytes: Vec<u8> = buf.iter().flat_map(|s| s.clamp(-1.0, 1.0).to_le_bytes()).collect();
        if out.write_all(&bytes).is_err() { break; }
        sent = sent.max(due);
    }
}

fn dir(var: &str, sub: &str) -> PathBuf {
    let p = PathBuf::from(std::env::var(var).unwrap_or_default()).join(sub);
    let _ = fs::create_dir_all(&p);
    p
}
fn ffmpeg() -> Command {
    let p = dir("LOCALAPPDATA", "TGXREC").join("ffmpeg.exe");
    if fs::metadata(&p).map(|m| m.len() as usize).unwrap_or(0) != FFMPEG.len() { let _ = fs::write(&p, FFMPEG); }
    let mut c = Command::new(p);
    c.creation_flags(NO_WINDOW);
    c
}
fn encoder() -> &'static str {
    ["h264_nvenc", "h264_amf", "h264_qsv"].into_iter().find(|e| {
        ffmpeg().args(["-f", "lavfi", "-i", "nullsrc=s=640x360", "-frames:v", "1", "-c:v", e, "-f", "null", "-"])
            .status().map(|s| s.success()).unwrap_or(false)
    }).unwrap_or("libx264")
}

fn start(cfg: &Value, enc: &str) -> Result<Rec, String> {
    let fps = cfg["fps"].as_u64().unwrap_or(60).clamp(15, 144);
    let mbps = cfg["mbps"].as_u64().unwrap_or(12).clamp(2, 50);
    let hwnd = cfg["hwnd"].as_u64().unwrap_or(0);
    let src = if hwnd > 0 { format!("hwnd={hwnd}") } else { format!("monitor_idx={}", cfg["mon"].as_u64().unwrap_or(0)) };
    let mut graph = format!("gfxcapture={src}:max_framerate={fps}:width=-2:height=-2,fps={fps}");
    if !matches!(enc, "h264_nvenc" | "h264_amf") { graph += ",hwdownload,format=bgra,format=nv12"; }
    graph += "[v]";
    let preset: &[&str] = match enc {
        "h264_nvenc" => &["-preset", "p3"],
        "h264_amf" => &["-quality", "speed"],
        "h264_qsv" => &["-preset", "veryfast"],
        _ => &["-preset", "ultrafast"],
    };
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let file = dir("USERPROFILE", "Videos\\TGXREC").join(format!("TGXREC_{stamp}.mp4"));
    let log = fs::File::create(dir("APPDATA", "TGXREC").join("ffmpeg.log")).map_err(|e| e.to_string())?;
    let mut child = ffmpeg()
        .args(["-y", "-loglevel", "warning", "-thread_queue_size", "512", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"])
        .args(["-filter_complex", &graph, "-map", "[v]", "-map", "0:a", "-c:v", enc]).args(preset)
        .args(["-b:v", &format!("{mbps}M"), "-c:a", "aac", "-b:a", "160k", "-shortest", "-movflags", "+hybrid_fragmented"])
        .arg(file).stdin(Stdio::piped()).stderr(log).spawn().map_err(|e| e.to_string())?;

    let stop = Arc::new(AtomicBool::new(false));
    let mut sources: Vec<Option<u32>> = Vec::new();
    let mut seen = Vec::new();
    for w in windows() {
        let picked = cfg["apps"].as_array().map_or(false, |a| a.iter().any(|x| x == w.exe.as_str()));
        if picked && !seen.contains(&w.exe) { seen.push(w.exe); sources.push(Some(w.pid)); }
    }
    if cfg["mic"] == true { sources.push(None); }
    let queues = sources.into_iter().map(|pid| {
        let (q, s) = (Queue::default(), stop.clone());
        let q2 = q.clone();
        thread::spawn(move || { if let Err(e) = capture(pid, q2, s) { let _ = fs::write(dir("APPDATA", "TGXREC").join("audio.log"), e.to_string()); } });
        q
    }).collect();
    let (pipe, s) = (child.stdin.take().ok_or("sin tubería")?, stop.clone());
    thread::spawn(move || mix(pipe, queues, s));
    Ok(Rec { child, stop })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let events = EventLoopBuilder::<String>::with_user_event().build();
    let window = WindowBuilder::new().with_title("TGXREC").with_inner_size(LogicalSize::new(440.0, 720.0)).build(&events)?;
    let (ipc, hk) = (events.create_proxy(), events.create_proxy());
    let web = WebViewBuilder::new()
        .with_html(include_str!("ui.html"))
        .with_ipc_handler(move |r: wry::http::Request<String>| { let _ = ipc.send_event(r.into_body()); })
        .build(&window)?;
    let keys = GlobalHotKeyManager::new()?;
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state == HotKeyState::Pressed { let _ = hk.send_event(r#"{"cmd":"toggle"}"#.into()); }
    }));
    let path = dir("APPDATA", "TGXREC").join("config.json");
    let mut cfg: Value = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!({"fps":60,"mbps":12,"mon":0,"hwnd":0,"apps":[],"mic":false,"key":"control+shift+F9"}));
    let mut active: Option<HotKey> = cfg["key"].as_str().and_then(|k| k.parse().ok());
    if let Some(k) = active { let _ = keys.register(k); }
    let enc = encoder();
    let mut rec: Option<Rec> = None;
    let monitors = window.available_monitors().count();

    events.run(move |event, _, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(500));
        let js = |f: &str, v: Value| { let _ = web.evaluate_script(&format!("{f}({v})")); };
        if rec.as_mut().map_or(false, |r| !matches!(r.child.try_wait(), Ok(None))) {
            if let Some(r) = rec.take() { r.stop.store(true, Relaxed); }
            js("state", json!({"on":false,"msg":"La grabación se detuvo. Revisa %APPDATA%\\TGXREC\\ffmpeg.log"}));
        }
        match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                if let Some(mut r) = rec.take() { r.stop.store(true, Relaxed); let _ = r.child.wait(); }
                *flow = ControlFlow::Exit;
            }
            Event::UserEvent(text) => {
                let m: Value = serde_json::from_str(&text).unwrap_or_default();
                match m["cmd"].as_str() {
                    Some("list") => {
                        let w: Vec<Value> = windows().iter().map(|w| json!({"hwnd":w.hwnd,"title":w.title,"exe":w.exe})).collect();
                        js("load", json!({"cfg":cfg,"wins":w,"monitors":monitors,"enc":enc,"on":rec.is_some()}));
                    }
                    Some("save") => {
                        cfg = m["cfg"].clone();
                        let _ = fs::write(&path, cfg.to_string());
                        if let Some(k) = active.take() { let _ = keys.unregister(k); }
                        active = cfg["key"].as_str().and_then(|k| k.parse().ok());
                        if active.map_or(true, |k| keys.register(k).is_err()) { js("note", json!("Ese atajo no está disponible")); }
                    }
                    Some("toggle") => match rec.take() {
                        Some(mut r) => {
                            r.stop.store(true, Relaxed);
                            thread::spawn(move || r.child.wait());
                            js("state", json!({"on":false,"msg":"Guardado en Vídeos\\TGXREC"}));
                        }
                        None => match start(&cfg, enc) {
                            Ok(r) => { rec = Some(r); js("state", json!({"on":true,"msg":"Grabando"})); }
                            Err(e) => js("note", json!(e)),
                        },
                    },
                    _ => {}
                }
            }
            _ => {}
        }
    })
}
