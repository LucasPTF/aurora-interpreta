//! Interpreta: translation of the conversations by the Interpreta app running
//! on this PC. The app listens on 127.0.0.1 only and writes its port and a
//! secret to `%APPDATA%\Interpreta\bridge.json`; every request carries the
//! secret. Nothing leaves the PC from here: the app does the translating.
//!
//! A line is asked once, on a thread of its own, the first time it is drawn;
//! the answer is kept by the line's identity (speaker, time, text) and the
//! conversation is redrawn when it comes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use uuid::Uuid;

use aurora_net::ChatType;

use crate::world::{ChatKind, ChatLine, Origin};

/// How long to wait before asking again after the app did not answer
/// (closed, or starting).
const RETRY: Duration = Duration::from_secs(15);

#[derive(Clone)]
enum State {
    Pending,
    Done(String),
    /// Nothing to show: already in the reader's language, or only symbols.
    Skip,
    Failed(Instant),
}

fn store() -> &'static Mutex<HashMap<u64, State>> {
    static STORE: OnceLock<Mutex<HashMap<u64, State>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(line: &ChatLine) -> u64 {
    let mut h = DefaultHasher::new();
    line.source.hash(&mut h);
    line.time.hash(&mut h);
    line.text.hash(&mut h);
    h.finish()
}

/// The key of the nearby chat in the conversations file: it has no
/// conversation id of its own, so the nil UUID stands for it (no IM or group
/// session ever has it).
pub const NEARBY: Uuid = Uuid::nil();

/// Whether a line is one to translate, received during this session, in a
/// conversation where the user turned translation on (nothing is translated
/// by default): a resident's private message (the switch of its conversation,
/// which is the line's source), or what another avatar says, whispers or
/// shouts in the nearby chat (the nearby switch: there the source is the
/// speaker). Objects, system lines and our own lines never are.
fn wanted(line: &ChatLine, own: bool) -> bool {
    if own || line.origin != Origin::Live || line.text.trim().is_empty() {
        return false;
    }
    match line.kind {
        ChatKind::Im => out_lang(&line.source).is_some(),
        ChatKind::Local(ChatType::Normal | ChatType::Whisper | ChatType::Shout) => out_lang(&NEARBY).is_some(),
        _ => false,
    }
}

/// How many translations of nearby lines may be running at once; a busy place
/// says many lines, and each one holds a thread and a request to the app.
const NEARBY_MAX: usize = 4;

/// The nearby translations running now.
static NEARBY_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Gives back its place when the translation ends, however it ends.
struct NearbySlot;

impl Drop for NearbySlot {
    fn drop(&mut self) {
        NEARBY_RUNNING.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Takes a place among the running nearby translations, if one is free.
fn take_nearby_slot() -> Option<NearbySlot> {
    use std::sync::atomic::Ordering;
    NEARBY_RUNNING
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < NEARBY_MAX).then_some(n + 1))
        .ok()
        .map(|_| NearbySlot)
}

/// The translation to show under the line, once it has come. Asks for it the
/// first time the line is drawn.
pub fn translation(ctx: &egui::Context, line: &ChatLine, own: bool) -> Option<String> {
    if !wanted(line, own) {
        return None;
    }
    let k = key(line);
    let mut map = store().lock().ok()?;
    match map.get(&k) {
        Some(State::Done(t)) => return Some(t.clone()),
        Some(State::Pending | State::Skip) => return None,
        Some(State::Failed(at)) if at.elapsed() < RETRY => return None,
        _ => {}
    }
    // nearby lines wait for a free place: the line stays unasked and is
    // drawn again shortly, so the queue is the lines on screen
    let slot = if line.kind == ChatKind::Im {
        None
    } else {
        match take_nearby_slot() {
            Some(s) => Some(s),
            None => {
                ctx.request_repaint_after(Duration::from_millis(400));
                return None;
            }
        }
    };
    map.insert(k, State::Pending);
    drop(map);
    let text = line.text.clone();
    let ctx = ctx.clone();
    std::thread::Builder::new()
        .name("interpreta".into())
        .spawn(move || {
            let _slot = slot;
            let state = match ask(&text, "in", None) {
                Ok((Some(t), _)) => State::Done(t),
                Ok((None, _)) => State::Skip,
                Err(_) => State::Failed(Instant::now()),
            };
            if let Ok(mut map) = store().lock() {
                map.insert(k, state);
            }
            ctx.request_repaint();
        })
        .ok();
    None
}

/// Asks the app; the first value is `None` when there is nothing to show, the
/// second the detected source language (empty when unknown).
fn ask(text: &str, dir: &str, target: Option<&str>) -> Result<(Option<String>, String), String> {
    let mut body = serde_json::json!({ "text": text, "dir": dir });
    if let Some(t) = target {
        body["target"] = serde_json::Value::String(t.to_owned());
    }
    let body = body.to_string();
    let v = match request_launching("POST", "/translate", &body) {
        Ok(v) => v,
        Err(e) => {
            set_error(e.clone());
            return Err(e);
        }
    };
    if v["ok"].as_bool() != Some(true) {
        let e = v["error"].as_str().unwrap_or("erro").to_owned();
        set_error(e.clone());
        return Err(e);
    }
    clear_error();
    let src = v["src"].as_str().unwrap_or("").trim().to_lowercase();
    let out = v["text"].as_str().unwrap_or("").trim();
    if v["skipped"].as_bool() == Some(true) || out.is_empty() || out == text.trim() {
        return Ok((None, src));
    }
    Ok((Some(out.to_owned()), src))
}

fn interpreta_dir() -> Option<std::path::PathBuf> {
    let appdata = std::env::var("APPDATA").ok()?;
    Some(std::path::Path::new(&appdata).join("Interpreta"))
}

/// The port and secret of the running app, from its bridge file.
fn read_bridge() -> Option<(u16, String)> {
    let text = std::fs::read_to_string(interpreta_dir()?.join("bridge.json")).ok()?;
    let info: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let port = u16::try_from(info["port"].as_u64()?).ok()?;
    let token = info["token"].as_str()?.to_owned();
    Some((port, token))
}

/// The bridge, when its port accepts a connection.
fn reachable_bridge() -> Option<(u16, String)> {
    let (port, token) = read_bridge()?;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok()?;
    Some((port, token))
}

/// Where the app's program is: the path it recorded when it last started, else
/// beside this program.
fn find_exe() -> Option<std::path::PathBuf> {
    if let Some(text) = interpreta_dir().and_then(|d| std::fs::read_to_string(d.join("install.json")).ok())
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
        && let Some(exe) = v["exe"].as_str()
    {
        let p = std::path::PathBuf::from(exe);
        if p.is_file() {
            return Some(p);
        }
    }
    let beside = std::env::current_exe().ok()?.parent()?.join("Interpreta.exe");
    beside.is_file().then_some(beside)
}

/// Starts the app hidden (`--background`) when its bridge is not reachable; at
/// most one attempt every 30 s. Blocks for the connection test only, so call it
/// from a thread that may wait.
fn ensure_running() {
    if reachable_bridge().is_some() {
        return;
    }
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let Ok(mut last) = LAST.lock() else { return };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
            return;
        }
        *last = Some(Instant::now());
    }
    let Some(exe) = find_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--background")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NO_WINDOW
        cmd.creation_flags(0x0000_0008 | 0x0800_0000);
    }
    let _ = cmd.spawn();
}

/// Waits up to `secs` for the bridge to answer.
fn wait_bridge(secs: u64) -> Option<(u16, String)> {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(b) = reachable_bridge() {
            return Some(b);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Fired once from the interface: starts the app in the background if it is not
/// running, so that it is ready when a conversation needs it.
pub fn warm_up() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::thread::Builder::new().name("interpreta-start".into()).spawn(ensure_running).ok();
    });
}

/// Brings the app's window to the front, starting it first if needed.
pub fn open_settings() {
    std::thread::Builder::new()
        .name("interpreta-show".into())
        .spawn(|| {
            ensure_running();
            if let Some((port, token)) = wait_bridge(10) {
                let _ = send(port, &token, "POST", "/show", "{}");
            } else {
                set_error(not_running_message());
            }
        })
        .ok();
}

fn not_running_message() -> String {
    if find_exe().is_none() {
        "Interpreta não está aberto (não encontrei o programa)".to_owned()
    } else {
        "Interpreta não respondeu".to_owned()
    }
}

/// One request to the app; the error says whether it was the connection.
fn send(port: u16, token: &str, method: &str, path: &str, body: &str) -> Result<serde_json::Value, (bool, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| (true, e.to_string()))?;
    s.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let req = format!(
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nX-Interpreta-Token: {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).map_err(|e| (false, e.to_string()))?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).map_err(|e| (false, e.to_string()))?;
    let resp = String::from_utf8_lossy(&resp);
    let json = resp.split_once("\r\n\r\n").map(|(_, b)| b).ok_or((false, "resposta".to_owned()))?;
    serde_json::from_str(json).map_err(|e| (false, e.to_string()))
}

/// A request that starts the app and waits for it (up to 10 s) when the bridge
/// is not reachable, retrying once if the connection fails. Runs on worker
/// threads only. The error is the message to show the user.
fn request_launching(method: &str, path: &str, body: &str) -> Result<serde_json::Value, String> {
    for attempt in 0..2 {
        let bridge = match reachable_bridge() {
            Some(b) => b,
            None => {
                ensure_running();
                wait_bridge(10).ok_or_else(not_running_message)?
            }
        };
        match send(bridge.0, &bridge.1, method, path, body) {
            Ok(v) => return Ok(v),
            Err((true, _)) if attempt == 0 => {}
            Err(_) => return Err("Interpreta não respondeu".to_owned()),
        }
    }
    Err("Interpreta não respondeu".to_owned())
}

type LastError = Mutex<Option<(String, Instant)>>;

fn last_error_slot() -> &'static LastError {
    static E: OnceLock<LastError> = OnceLock::new();
    E.get_or_init(|| Mutex::new(None))
}

fn set_error(msg: String) {
    if let Ok(mut e) = last_error_slot().lock() {
        *e = Some((msg, Instant::now()));
    }
}

fn clear_error() {
    if let Ok(mut e) = last_error_slot().lock() {
        *e = None;
    }
}

/// The last failure talking to the app, if it is recent (5 minutes).
pub fn last_error() -> Option<String> {
    let e = last_error_slot().lock().ok()?;
    e.as_ref().filter(|(_, at)| at.elapsed() < Duration::from_secs(300)).map(|(m, _)| m.clone())
}

/// The languages offered for what the user sends: (code, label).
pub const LANGUAGES: &[(&str, &str)] = &[
    ("EN-US", "Inglês"),
    ("ES", "Espanhol"),
    ("FR", "Francês"),
    ("IT", "Italiano"),
    ("DE", "Alemão"),
    ("JA", "Japonês"),
    ("KO", "Coreano"),
    ("ZH", "Chinês"),
    ("RU", "Russo"),
    ("TR", "Turco"),
    ("NL", "Holandês"),
    ("PL", "Polonês"),
    ("AR", "Árabe"),
    ("PT-BR", "Português"),
];

/// The short form of a language code for the box ("EN-US" -> "EN").
pub fn short_code(code: &str) -> &str {
    code.split('-').next().unwrap_or(code)
}

fn conversations_path() -> Option<std::path::PathBuf> {
    let appdata = std::env::var("APPDATA").ok()?;
    Some(std::path::Path::new(&appdata).join("Interpreta").join("aurora-conversations.json"))
}

/// The conversations whose outgoing lines are translated, with the language
/// chosen for each. Read from disk the first time it is needed; a missing or
/// corrupt file reads as empty.
fn out_langs() -> &'static Mutex<HashMap<Uuid, String>> {
    static M: OnceLock<Mutex<HashMap<Uuid, String>>> = OnceLock::new();
    M.get_or_init(|| {
        let mut map = HashMap::new();
        if let Some(text) = conversations_path().and_then(|p| std::fs::read_to_string(p).ok())
            && let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
        {
            for (k, v) in obj {
                if let (Ok(id), Some(code)) = (Uuid::parse_str(&k), v.as_str()) {
                    let code = code.trim().to_uppercase();
                    if !code.is_empty() {
                        map.insert(id, code);
                    }
                }
            }
        }
        Mutex::new(map)
    })
}

fn save_out_langs(map: &HashMap<Uuid, String>) {
    let Some(path) = conversations_path() else { return };
    let obj: serde_json::Map<String, serde_json::Value> = map
        .iter()
        .map(|(id, code)| (id.to_string(), serde_json::Value::String(code.clone())))
        .collect();
    let Ok(text) = serde_json::to_string_pretty(&serde_json::Value::Object(obj)) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // written beside the file, then renamed over it
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The language what the user sends to `to` is translated into, when the
/// translation is on for that conversation.
pub fn out_lang(to: &Uuid) -> Option<String> {
    out_langs().lock().ok()?.get(to).cloned()
}

/// Turns the translation of what is sent to `to` on (with a language) or off
/// (`None`), and remembers it.
pub fn set_out_lang(to: Uuid, lang: Option<String>) {
    if lang.is_none() {
        clear_preview(&to);
    }
    if let Ok(mut m) = out_langs().lock() {
        match lang {
            Some(l) => m.insert(to, l),
            None => m.remove(&to),
        };
        save_out_langs(&m);
    }
}

/// What came back from translating a typed line, to put in the box.
pub struct Arrived {
    /// The translation, or the original when it could not be had.
    pub text: String,
    pub original: String,
    pub translated: bool,
}

#[derive(Default)]
struct Previews {
    /// Conversations whose line is being translated.
    busy: HashSet<Uuid>,
    /// Results waiting for their conversation to be shown.
    arrived: HashMap<Uuid, Arrived>,
    /// Conversations whose box holds a translated preview: the original typed.
    shown: HashMap<Uuid, String>,
}

fn previews() -> &'static Mutex<Previews> {
    static M: OnceLock<Mutex<Previews>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Previews::default()))
}

/// Whether a line of `to` is being translated.
pub fn is_busy(to: &Uuid) -> bool {
    previews().lock().is_ok_and(|p| p.busy.contains(to))
}

/// The line typed for `to` while its preview sits in the box.
pub fn preview_original(to: &Uuid) -> Option<String> {
    previews().lock().ok()?.shown.get(to).cloned()
}

/// The result for `to`, once it has come; a translation becomes the preview.
pub fn take_arrived(to: &Uuid) -> Option<Arrived> {
    let mut p = previews().lock().ok()?;
    let a = p.arrived.remove(to)?;
    if a.translated {
        p.shown.insert(*to, a.original.clone());
    }
    Some(a)
}

/// Forgets the preview of `to`; returns the original typed.
pub fn clear_preview(to: &Uuid) -> Option<String> {
    previews().lock().ok()?.shown.remove(to)
}

/// The preview of `to` is sent as it stands (`sent`): its original is kept to
/// show under our line. False when there was no preview.
pub fn finish_preview(to: &Uuid, sent: &str) -> bool {
    match clear_preview(to) {
        Some(original) => {
            // a preview equal to its original has nothing to show under the line
            if !same_text(sent, &original) {
                remember_original(sent, &original);
            }
            true
        }
        None => false,
    }
}

/// Whether two texts are the same for translation purposes (trim, case ignored).
fn same_text(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Whether `text` has at least one letter; punctuation, digits, emoji, symbols
/// and spaces alone have nothing to translate.
fn has_letters(text: &str) -> bool {
    text.chars().any(char::is_alphabetic)
}

/// How many sent translations keep their original (oldest dropped first).
const ORIGINALS_MAX: usize = 200;

type Originals = (HashMap<String, String>, VecDeque<String>);

/// What was typed, by the translated text that was sent, to show it under our
/// own line.
fn originals() -> &'static Mutex<Originals> {
    static M: OnceLock<Mutex<Originals>> = OnceLock::new();
    M.get_or_init(|| Mutex::new((HashMap::new(), VecDeque::new())))
}

fn remember_original(translated: &str, original: &str) {
    if let Ok(mut g) = originals().lock() {
        let (map, order) = &mut *g;
        if map.insert(translated.to_owned(), original.to_owned()).is_none() {
            order.push_back(translated.to_owned());
        }
        while order.len() > ORIGINALS_MAX {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
    }
}

/// Whether what the user typed in the conversation `to` is to be translated
/// before it is sent: translation is on for it and the line is not empty nor a
/// command. The app need not be running: the worker starts it and waits.
pub fn wants_out(to: &Uuid, text: &str) -> bool {
    let t = text.trim();
    out_lang(to).is_some() && !t.is_empty() && !t.starts_with('/') && has_letters(t)
}

#[cfg(test)]
mod out_tests {
    use super::*;

    #[test]
    fn has_letters_ignores_symbol_only_lines() {
        for s in ["?", "...", ":)", "😂😂", "👍", "123", "<3", "  ", "!!"] {
            assert!(!has_letters(s), "{s}");
        }
        for s in ["ok?", "kkkk", "é", "a1"] {
            assert!(has_letters(s), "{s}");
        }
    }

    #[test]
    fn same_text_trims_and_ignores_case() {
        assert!(same_text(" Hello ", "hello"));
        assert!(!same_text("hello", "hell"));
    }
}

/// Translates what the user typed for `to` on a thread of its own. The line is
/// not sent: the result comes back through `take_arrived`, to be put in the
/// box as a preview. On any failure the original comes back unchanged.
pub fn queue_out(ctx: &egui::Context, to: Uuid, text: String) {
    let Some(lang) = out_lang(&to) else {
        deliver(ctx, to, text.clone(), text, false);
        return;
    };
    if let Ok(mut p) = previews().lock() {
        p.busy.insert(to);
    }
    // one worker, in order: two lines typed quickly come back in order
    let tx = out_worker().lock().ok().and_then(|g| g.clone());
    match tx {
        Some(tx) => {
            if let Err(std::sync::mpsc::SendError((ctx, to, text, _))) = tx.send((ctx.clone(), to, text, lang)) {
                set_error("não foi possível iniciar a tradução".to_owned());
                deliver(&ctx, to, text.clone(), text, false);
            }
        }
        // no worker could be started: the original comes back, with a warning
        None => {
            set_error("não foi possível iniciar a tradução".to_owned());
            deliver(ctx, to, text.clone(), text, false);
        }
    }
}

type OutJob = (egui::Context, Uuid, String, String);

fn deliver(ctx: &egui::Context, to: Uuid, text: String, original: String, translated: bool) {
    if let Ok(mut p) = previews().lock() {
        p.busy.remove(&to);
        p.arrived.insert(
            to,
            Arrived {
                text,
                original,
                translated,
            },
        );
    }
    ctx.request_repaint();
}

/// The worker that translates what the user typed, one line after the other.
fn out_worker() -> &'static Mutex<Option<std::sync::mpsc::Sender<OutJob>>> {
    static W: OnceLock<Mutex<Option<std::sync::mpsc::Sender<OutJob>>>> = OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<OutJob>();
        let started = std::thread::Builder::new().name("interpreta-out".into()).spawn(move || {
            for (ctx, to, text, lang) in rx {
                match ask(&text, "out", Some(&lang)) {
                    Ok((Some(t), _)) if !t.trim().is_empty() && !same_text(&t, &text) => deliver(&ctx, to, t, text, true),
                    // nothing to translate (skipped, empty or identical): the
                    // line itself is the preview, so the next Enter sends it
                    Ok(_) => deliver(&ctx, to, text.clone(), text, true),
                    // the app failed: the original comes back, with the warning
                    Err(_) => deliver(&ctx, to, text.clone(), text, false),
                }
            }
        });
        Mutex::new(started.ok().map(|_| tx))
    })
}

/// What the user typed, for one of our own lines that went out translated.
fn original_of(line: &ChatLine) -> Option<String> {
    if !line.kind.is_own() {
        return None;
    }
    originals().lock().ok()?.0.get(&line.text).cloned()
}

/// Draws the translation of `line` under it, once it has come: italic, in
/// the line's colour a little dimmed, wrapping in the space it is given.
pub fn show(ui: &mut egui::Ui, line: &ChatLine, own: bool, size: f32, color: egui::Color32) {
    if let Some(t) = translation(ui.ctx(), line, own).or_else(|| original_of(line)) {
        // a soft dark plate behind the translation, so it stands out from
        // the original without shouting
        ui.add_space(2.0);
        egui::Frame::new()
            .fill(egui::Color32::from_black_alpha(90)) // theme-guard: content — the translation's highlight
            .corner_radius(ui.visuals().widgets.inactive.corner_radius)
            .inner_margin(egui::Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.add(egui::Label::new(egui::RichText::new(t).italics().size(size).color(color)).wrap());
            });
    }
}
