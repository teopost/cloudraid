//! Interfaccia web di amministrazione: `cloudraid serve`.
//!
//! - Il server parte **bloccato**: il login usa la password del repository, che apre il repository
//!   e resta solo in memoria. Nessuna password salvata su disco.
//! - Le operazioni lunghe (scrub, riparazione, caricamenti, cancellazioni) girano una alla volta in
//!   background; la pagina ne segue l'avanzamento.
//! - Lo stato mostrato viene da un'istantanea aggiornata dopo ogni operazione, così la pagina risponde
//!   anche mentre un'operazione tiene occupato il repository.
//! - Pensato per stare dietro Traefik (HTTPS, solo LAN): cookie `Secure`, `SameSite=Strict`, e ogni
//!   richiesta che modifica qualcosa deve avere l'intestazione `X-Cloudraid: 1` (protezione CSRF).

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::backend::oauth::{Link, LinkPrompt, LinkState, Provider};
use crate::config::{valid_name, BackendConfig, BackendKind};
use crate::crypto::{self, random_hex, KeyFile};
use crate::setup::{self, NewBackend};
use crate::repo::{normalize, ScrubReport, LOCK_STALE_SECS};
use crate::{Config, ReadStats, Repo};

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = include_str!("../web/app.css");
const FAVICON: &str = include_str!("../web/favicon.svg");

const COOKIE: &str = "cloudraid_session";
const SESSION_IDLE: Duration = Duration::from_secs(60 * 60);
const SESSION_MAX: Duration = Duration::from_secs(12 * 60 * 60);
const HISTORY_LEN: usize = 50;
const JSON_LIMIT: u64 = 64 * 1024;

pub struct ServeOptions {
    pub listen: String,
    pub config: PathBuf,
    /// File dove tenere la cronologia delle operazioni (niente segreti).
    pub state: PathBuf,
    /// Cookie senza `Secure`: solo per provare in locale senza HTTPS.
    pub insecure_cookie: bool,
    /// Ogni quanto controllare se un altro processo (mount, riga di comando) ha salvato un indice
    /// più recente, mentre qualcuno usa l'interfaccia.
    pub watch: Duration,
}

/// Intervallo predefinito del controllo dell'indice.
pub const WATCH_EVERY: Duration = Duration::from_secs(15);

/// Il controllo dell'indice si fa solo se qualcuno ha usato l'interfaccia negli ultimi minuti:
/// niente richieste ai servizi cloud quando la pagina non è aperta.
const WATCH_ACTIVE: Duration = Duration::from_secs(5 * 60);

/// Avvia il server e restituisce l'indirizzo su cui ascolta (utile ai test con la porta 0).
pub fn start(opts: ServeOptions) -> Result<SocketAddr> {
    let server = Server::http(&opts.listen).map_err(|e| anyhow!("impossibile ascoltare su {}: {e}", opts.listen))?;
    let addr = server.server_addr().to_ip().ok_or_else(|| anyhow!("indirizzo di ascolto non IP"))?;
    let app = Arc::new(App::new(opts));
    let watcher = app.clone();
    thread::spawn(move || loop {
        thread::sleep(watcher.opts.watch);
        watcher.watch_index();
    });
    thread::spawn(move || {
        for req in server.incoming_requests() {
            let app = app.clone();
            thread::spawn(move || app.handle(req));
        }
    });
    Ok(addr)
}

/// Avvia il server e non ritorna più.
pub fn serve(opts: ServeOptions) -> Result<()> {
    let addr = start(opts)?;
    eprintln!("cloudraid web in ascolto su http://{addr}");
    loop {
        thread::park();
    }
}

// ---------------------------------------------------------------------------------------------
// Stato

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Job {
    id: String,
    kind: String,
    label: String,
    started: u64,
    finished: Option<u64>,
    /// "running", "ok", "error"
    state: String,
    message: String,
    done: u64,
    total: u64,
    report: Option<ReportView>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ReportView {
    repair: bool,
    chunks: u64,
    shards_ok: u64,
    shards_missing: u64,
    shards_corrupt: u64,
    degraded_chunks: u64,
    repaired_shards: u64,
    unrepaired_shards: u64,
    lost_chunks: usize,
    lost_files: Vec<String>,
}

impl ReportView {
    fn new(r: &ScrubReport, repair: bool) -> Self {
        ReportView {
            repair,
            chunks: r.chunks,
            shards_ok: r.shards_ok,
            shards_missing: r.shards_missing,
            shards_corrupt: r.shards_corrupt,
            degraded_chunks: r.degraded_chunks,
            repaired_shards: r.repaired_shards,
            unrepaired_shards: r.unrepaired_shards,
            lost_chunks: r.lost_chunks.len(),
            lost_files: r.lost_files.clone(),
        }
    }
}

#[derive(Serialize, Clone)]
struct FileRow {
    path: String,
    size: u64,
    mtime: Option<i64>,
    chunks: usize,
}

#[derive(Serialize, Clone)]
struct BackendRow {
    name: String,
    kind: String,
    location: String,
    available: bool,
    shards: u64,
    bytes: u64,
    /// Tempo medio di lettura di un frammento, misurato da questo processo.
    latency_ms: Option<f64>,
    retired: bool,
    /// Spazio ancora utilizzabile da cloudraid (`None`: non noto).
    free: Option<u64>,
    provider_free: Option<u64>,
    provider_total: Option<u64>,
    limit: Option<u64>,
    same_device: Vec<String>,
}

#[derive(Serialize, Clone)]
struct LockRow {
    host: String,
    pid: u32,
    age: u64,
    stale: bool,
}

#[derive(Serialize, Clone)]
struct Snapshot {
    taken: u64,
    data_shards: usize,
    parity_shards: usize,
    generation: u64,
    total_size: u64,
    stored_size: u64,
    chunks: usize,
    files: Vec<FileRow>,
    /// Cartelle vuote create dal mount (le altre si ricavano dai file).
    dirs: Vec<String>,
    backends: Vec<BackendRow>,
    locks: Vec<LockRow>,
    /// Applicazioni OAuth configurate (servono per collegare Dropbox, OneDrive e Google Drive).
    apps: AppsView,
    /// Dove si possono creare cartelle locali.
    local_root: String,
    /// Byte di file che si possono ancora caricare (stima); `None` se non c'è un limite noto.
    capacity_left: Option<u64>,
    /// Per gli avvisi sull'affidabilità.
    reliability: crate::repo::Reliability,
}

#[derive(Serialize, Clone, Default)]
struct AppsView {
    dropbox: bool,
    onedrive: bool,
    gdrive: bool,
}

/// La cartella predefinita dei backend locali: accanto al mount del repository (/mnt/cloudraid/archivio),
/// fuori da /srv/docker e quindi fuori dal backup orario.
const DEFAULT_LOCAL_ROOT: &str = "/mnt/cloudraid/dischi";

/// La cartella sotto cui l'interfaccia può creare backend locali (quella montata nel container).
fn local_root() -> String {
    std::env::var("CLOUDRAID_LOCAL_ROOT").unwrap_or_else(|_| DEFAULT_LOCAL_ROOT.into())
}

/// `path` sta dentro `root` (una sottocartella, mai la radice stessa, senza `.` o `..`).
fn inside_root(root: &str, path: &str) -> bool {
    let root = root.trim_end_matches('/');
    path.starts_with(&format!("{root}/"))
        && !path.split('/').any(|p| p == ".." || p == ".")
        && path.trim_end_matches('/').len() > root.len() + 1
}

/// Un collegamento di account in corso: il flusso OAuth e, a collegamento fatto, il token.
/// Restano sul server: il browser vede solo l'identificativo.
struct PendingLink {
    link: Link,
    token: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct Persisted {
    history: Vec<Job>,
    /// I link pubblici (dalla 0.14; i file di stato più vecchi non li hanno).
    #[serde(default)]
    shares: Vec<Share>,
}

/// Un link pubblico per scaricare un file senza password. Su disco c'è solo l'`id`: il codice del
/// link è un hash con chiave dell'id (`share_code`), calcolabile solo a repository aperto.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Share {
    id: String,
    path: String,
    created: u64,
    /// Scadenza (secondi Unix); `None`: nessuna.
    expires: Option<u64>,
    #[serde(default)]
    downloads: u64,
    #[serde(default)]
    last: Option<u64>,
}

impl Share {
    fn expired(&self, at: u64) -> bool {
        self.expires.is_some_and(|e| at >= e)
    }
}

/// Il codice di un link pubblico: 256 bit, impossibili da indovinare.
fn share_code(key: &[u8; 32], id: &str) -> blake3::Hash {
    blake3::keyed_hash(key, id.as_bytes())
}

/// Durata massima di un link con scadenza (10 anni).
const SHARE_MAX_DAYS: u64 = 3650;

struct Session {
    created: Instant,
    seen: Instant,
}

struct App {
    opts: ServeOptions,
    repo: Mutex<Option<Repo>>,
    snapshot: Mutex<Option<Snapshot>>,
    job: Mutex<Option<Job>>,
    history: Mutex<Vec<Job>>,
    sessions: Mutex<HashMap<String, Session>>,
    failures: Mutex<u32>,
    /// Un solo login che apre il repository alla volta (può richiedere decine di secondi con rclone).
    opening: Mutex<()>,
    /// Copia della chiave cifrata, per verificare la password anche mentre un'operazione occupa il repository.
    keyfile: Mutex<Option<KeyFile>>,
    /// Collegamenti di account in corso.
    links: Mutex<HashMap<String, PendingLink>>,
    /// Link pubblici ai file, salvati in `state` insieme alla cronologia.
    shares: Mutex<Vec<Share>>,
    /// Chiave dei codici dei link: c'è solo dopo il primo accesso (il repository è aperto).
    share_key: Mutex<Option<[u8; 32]>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn take_snapshot(repo: &Repo) -> Snapshot {
    let ix = repo.index();
    let cfg = repo.config();
    let has = |p: Provider| p.client(&cfg.apps).is_ok();
    Snapshot {
        apps: AppsView { dropbox: has(Provider::Dropbox), onedrive: has(Provider::OneDrive), gdrive: has(Provider::Google) },
        local_root: local_root(),
        capacity_left: repo.capacity_left(),
        reliability: repo.reliability(),
        taken: now(),
        data_shards: cfg.data_shards,
        parity_shards: cfg.parity_shards,
        generation: ix.generation,
        total_size: ix.files.values().map(|f| f.size).sum(),
        stored_size: ix.chunks.values().map(|c| c.plain_len).sum(),
        chunks: ix.chunks.len(),
        files: ix
            .files
            .iter()
            .map(|(p, f)| FileRow { path: p.clone(), size: f.size, mtime: f.mtime, chunks: f.chunks.len() })
            .collect(),
        dirs: ix.dirs.iter().cloned().collect(),
        backends: repo
            .status()
            .into_iter()
            .map(|b| BackendRow {
                name: b.name,
                kind: b.kind,
                location: b.location,
                available: b.available,
                shards: b.shards,
                bytes: b.bytes,
                latency_ms: b.latency_ms,
                retired: b.retired,
                free: b.free,
                provider_free: b.provider_free,
                provider_total: b.provider_total,
                limit: b.limit,
                same_device: b.same_device,
            })
            .collect(),
        locks: repo
            .locks()
            .into_iter()
            .map(|l| {
                let age = now().saturating_sub(l.time);
                LockRow { host: l.host, pid: l.pid, age, stale: age >= LOCK_STALE_SECS }
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------------------------
// Risposte

type Resp = Response<std::io::Cursor<Vec<u8>>>;

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("intestazione valida")
}

fn json_resp(code: u16, v: &Value) -> Resp {
    Response::from_string(v.to_string())
        .with_status_code(code)
        .with_header(header("Content-Type", "application/json; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
}

fn error(code: u16, msg: impl Into<String>) -> Resp {
    json_resp(code, &json!({ "error": msg.into() }))
}

/// Risposta in testo semplice, per chi apre un link pubblico nel browser.
fn plain(code: u16, msg: &str) -> Resp {
    Response::from_string(format!("{msg}\n"))
        .with_status_code(code)
        .with_header(header("Content-Type", "text/plain; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Robots-Tag", "noindex, nofollow"))
        .with_header(header("X-Content-Type-Options", "nosniff"))
}

const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; \
                   connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'";

fn static_resp(body: &str, mime: &str) -> Resp {
    Response::from_string(body)
        .with_header(header("Content-Type", mime))
        .with_header(header("Cache-Control", "no-cache"))
        .with_header(header("Content-Security-Policy", CSP))
        .with_header(header("X-Content-Type-Options", "nosniff"))
}

/// Codifica per `filename*=` (RFC 5987).
fn enc_filename(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn decode_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query(url: &str) -> HashMap<String, String> {
    url.split_once('?')
        .map(|(_, q)| {
            q.split('&')
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let (k, v) = p.split_once('=').unwrap_or((p, ""));
                    (decode_component(k), decode_component(v))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn get_header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.to_string().eq_ignore_ascii_case(name)).map(|h| h.value.as_str())
}

fn read_json(req: &mut Request) -> Result<Value, Resp> {
    let mut body = String::new();
    req.as_reader()
        .take(JSON_LIMIT)
        .read_to_string(&mut body)
        .map_err(|_| error(400, "richiesta non leggibile"))?;
    if body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&body).map_err(|_| error(400, "JSON non valido"))
}

// ---------------------------------------------------------------------------------------------

impl App {
    fn new(opts: ServeOptions) -> App {
        let saved = fs::read(&opts.state)
            .ok()
            .and_then(|d| serde_json::from_slice::<Persisted>(&d).ok())
            .unwrap_or_default();
        let (history, shares) = (saved.history, saved.shares);
        App {
            opts,
            repo: Mutex::new(None),
            snapshot: Mutex::new(None),
            job: Mutex::new(None),
            history: Mutex::new(history),
            sessions: Mutex::new(HashMap::new()),
            failures: Mutex::new(0),
            opening: Mutex::new(()),
            keyfile: Mutex::new(None),
            links: Mutex::new(HashMap::new()),
            shares: Mutex::new(shares),
            share_key: Mutex::new(None),
        }
    }

    fn persist(&self) {
        let data = Persisted { history: lock(&self.history).clone(), shares: lock(&self.shares).clone() };
        let tmp = self.opts.state.with_extension("tmp");
        let ok = serde_json::to_vec_pretty(&data)
            .ok()
            .and_then(|json| fs::write(&tmp, json).ok())
            .and_then(|_| fs::rename(&tmp, &self.opts.state).ok());
        if ok.is_none() {
            eprintln!("attenzione: impossibile salvare {}", self.opts.state.display());
        }
    }

    fn session_from(&self, req: &Request) -> Option<String> {
        let cookies = get_header(req, "Cookie")?;
        let token = cookies.split(';').filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == COOKIE)?.1;
        let mut sessions = lock(&self.sessions);
        let now = Instant::now();
        sessions.retain(|_, s| now.duration_since(s.seen) < SESSION_IDLE && now.duration_since(s.created) < SESSION_MAX);
        let s = sessions.get_mut(token)?;
        s.seen = now;
        Some(token.to_string())
    }

    fn cookie(&self, value: &str, max_age: u64) -> Header {
        let secure = if self.opts.insecure_cookie { "" } else { "; Secure" };
        header("Set-Cookie", &format!("{COOKIE}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"))
    }

    fn handle(self: Arc<Self>, mut req: Request) {
        let url = req.url().to_string();
        let path = url.split('?').next().unwrap_or("/").to_string();
        let method = req.method().clone();

        // pagine statiche e controllo di salute: senza login
        let static_page = match (&method, path.as_str()) {
            (Method::Get, "/healthz") => Some(Response::from_string("ok").with_header(header("Content-Type", "text/plain"))),
            (Method::Get, "/") | (Method::Get, "/index.html") => {
                // dietro Traefik con StripPrefix (es. /cloudraid) la pagina deve sapere da dove è servita
                let prefix = get_header(&req, "X-Forwarded-Prefix")
                    .unwrap_or("")
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_'))
                    .collect::<String>();
                let base = format!("{}/", prefix.trim_end_matches('/'));
                Some(static_resp(&INDEX_HTML.replace("{{BASE}}", &base), "text/html; charset=utf-8"))
            }
            (Method::Get, "/app.js") => Some(static_resp(APP_JS, "text/javascript; charset=utf-8")),
            (Method::Get, "/app.css") => Some(static_resp(APP_CSS, "text/css; charset=utf-8")),
            (Method::Get, "/favicon.svg") => Some(static_resp(FAVICON, "image/svg+xml")),
            _ => None,
        };
        if let Some(resp) = static_page {
            let _ = req.respond(resp);
            return;
        }
        // link pubblici: senza login, solo GET (niente da proteggere dal CSRF)
        if let Some(code) = path.strip_prefix("/s/") {
            if method == Method::Get {
                self.public_download(req, code.to_string());
            } else {
                let _ = req.respond(plain(405, "Operazione non permessa."));
            }
            return;
        }
        if !path.starts_with("/api/") {
            let _ = req.respond(error(404, "pagina non trovata"));
            return;
        }

        // protezione CSRF: le modifiche arrivano solo dalla pagina (intestazione impossibile da
        // aggiungere da un altro sito senza un preflight CORS, che qui non viene mai autorizzato)
        if method != Method::Get && get_header(&req, "X-Cloudraid") != Some("1") {
            let _ = req.respond(error(403, "richiesta non autorizzata"));
            return;
        }

        if (method.clone(), path.as_str()) == (Method::Post, "/api/login") {
            let resp = self.login(&mut req);
            let _ = req.respond(resp);
            return;
        }

        let session = self.session_from(&req);
        if (method.clone(), path.as_str()) == (Method::Get, "/api/session") {
            let unlocked = lock(&self.keyfile).is_some();
            let _ = req.respond(json_resp(200, &json!({ "logged": session.is_some(), "unlocked": unlocked })));
            return;
        }
        let Some(session) = session else {
            let _ = req.respond(error(401, "accesso richiesto"));
            return;
        };

        let q = query(&url);
        match (method, path.as_str()) {
            (Method::Post, "/api/logout") => {
                lock(&self.sessions).remove(&session);
                let _ = req.respond(json_resp(200, &json!({"ok": true})).with_header(self.cookie("", 0)));
            }
            (Method::Get, "/api/status") => {
                let _ = req.respond(self.status());
            }
            (Method::Post, "/api/refresh") => {
                let r = self.start_job("refresh", "Aggiornamento dello stato".into(), move |repo, _| {
                    repo.reload()?;
                    repo.refresh_space();
                    Ok(("Stato aggiornato".into(), None))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/scrub") => {
                let repair = match read_json(&mut req) {
                    Ok(v) => v.get("repair").and_then(Value::as_bool).unwrap_or(false),
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                let (kind, label) =
                    if repair { ("repair", "Verifica e riparazione") } else { ("scrub", "Verifica dei frammenti") };
                let r = self.start_job(kind, label.into(), move |repo, progress| {
                    if repair {
                        repo.lock()?;
                    } else {
                        repo.reload()?;
                    }
                    let report = repo.scrub_with_progress(repair, &mut |d, t| progress(d, t))?;
                    let msg = if !report.lost_chunks.is_empty() {
                        format!("{} blocchi irrecuperabili, {} file danneggiati", report.lost_chunks.len(), report.lost_files.len())
                    } else if repair && report.repaired_shards > 0 {
                        format!("{} frammenti ricostruiti, {} non riparabili", report.repaired_shards, report.unrepaired_shards)
                    } else if report.degraded_chunks > 0 {
                        format!("{} blocchi con frammenti mancanti o danneggiati: serve la riparazione", report.degraded_chunks)
                    } else {
                        format!("Tutti i {} frammenti sono integri", report.shards_ok)
                    };
                    let lost = !report.lost_chunks.is_empty();
                    let view = ReportView::new(&report, repair);
                    if lost {
                        return Err(JobError::WithReport(msg, view));
                    }
                    Ok((msg, Some(view)))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/gc") | (Method::Post, "/api/rebalance") => {
                let dry_run = match read_json(&mut req) {
                    Ok(v) => v.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                let gc = path == "/api/gc";
                let (kind, label) = match (gc, dry_run) {
                    (true, true) => ("gc-check", "Ricerca dei frammenti orfani"),
                    (true, false) => ("gc", "Pulizia dei frammenti orfani"),
                    (false, true) => ("rebalance-check", "Simulazione del ribilanciamento"),
                    (false, false) => ("rebalance", "Ribilanciamento"),
                };
                let r = self.start_job(kind, label.into(), move |repo, progress| {
                    repo.lock()?;
                    let msg = if gc {
                        repo.gc(dry_run, &mut |d, t| progress(d, t))?.summary(dry_run)
                    } else {
                        repo.rebalance(dry_run, &mut |d, t| progress(d, t))?.summary(dry_run)
                    };
                    Ok((msg, None))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/retire") => {
                let (name, undo) = match read_json(&mut req) {
                    Ok(v) => (
                        v.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                        v.get("undo").and_then(Value::as_bool).unwrap_or(false),
                    ),
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                let label = if undo { format!("Rimessa in servizio di {name}") } else { format!("Dismissione di {name}") };
                let r = self.start_job(if undo { "unretire" } else { "retire" }, label, move |repo, progress| {
                    repo.lock()?;
                    if undo {
                        repo.unretire(&name)?;
                        return Ok((format!("{name} di nuovo in servizio: il ribilanciamento gli ridà una parte dei frammenti"), None));
                    }
                    Ok((repo.retire(&name, &mut |d, t| progress(d, t))?.summary(), None))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/backends/rename") => {
                let (name, new_name) = match read_json(&mut req) {
                    Ok(v) => {
                        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
                        (s("name"), s("new_name"))
                    }
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                if !valid_name(&new_name) {
                    let _ = req.respond(error(400, "nome non valido: usa lettere minuscole, cifre, - e _ (al massimo 40 caratteri)"));
                    return;
                }
                let config = self.opts.config.clone();
                let r = self.start_job("rename-backend", format!("Rinomina di {name} in {new_name}"), move |repo, _| {
                    repo.lock()?;
                    setup::rename_backend(&config, repo, &name, &new_name)?;
                    Ok((format!("{name} ora si chiama {new_name}"), None))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/backends/edit") => {
                let (name, new_name, limit) = match read_json(&mut req) {
                    Ok(v) => {
                        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
                        (s("name"), s("new_name"), v.get("limit_gb").and_then(Value::as_f64))
                    }
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                if !valid_name(&new_name) {
                    let _ = req.respond(error(400, "nome non valido: usa lettere minuscole, cifre, - e _ (al massimo 40 caratteri)"));
                    return;
                }
                if limit.is_some_and(|gb| !gb.is_finite() || gb <= 0.0) {
                    let _ = req.respond(error(400, "lo spazio allocato deve essere un numero di GB maggiore di zero, oppure vuoto"));
                    return;
                }
                let config = self.opts.config.clone();
                let r = self.start_job("edit-backend", format!("Modifica di {name}"), move |repo, _| {
                    repo.lock()?;
                    let mut done = Vec::new();
                    if new_name != name {
                        setup::rename_backend(&config, repo, &name, &new_name)?;
                        done.push(format!("ora si chiama {new_name}"));
                    }
                    let current = repo.config().backends.iter().find(|b| b.name == new_name).and_then(|b| b.limit_gb);
                    if current != limit {
                        setup::set_limit(&config, repo, &new_name, limit)?;
                        done.push(match limit {
                            Some(gb) => format!("spazio allocato {gb} GB"),
                            None => "nessuno spazio allocato: conta lo spazio libero del servizio".into(),
                        });
                    }
                    let msg = if done.is_empty() { "nessuna modifica".into() } else { done.join(", ") };
                    Ok((format!("{name}: {msg}"), None))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/backends/limit") => {
                let (name, limit) = match read_json(&mut req) {
                    Ok(v) => (
                        v.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                        v.get("limit_gb").and_then(Value::as_f64),
                    ),
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                if limit.is_some_and(|gb| !gb.is_finite() || gb <= 0.0) {
                    let _ = req.respond(error(400, "il limite deve essere un numero di GB maggiore di zero"));
                    return;
                }
                let config = self.opts.config.clone();
                let label = match limit {
                    Some(gb) => format!("Limite di {name}: {gb} GB"),
                    None => format!("Limite di {name} tolto"),
                };
                let r = self.start_job("limit-backend", label, move |repo, _| {
                    repo.lock()?;
                    setup::set_limit(&config, repo, &name, limit)?;
                    Ok((
                        match limit {
                            Some(gb) => format!("{name}: cloudraid userà al massimo {gb} GB"),
                            None => format!("{name}: nessun limite, conta lo spazio libero del servizio"),
                        },
                        None,
                    ))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/link/start") => {
                let resp = self.link_start(&mut req);
                let _ = req.respond(resp);
            }
            (Method::Post, "/api/link/check") => {
                let resp = self.link_check(&mut req);
                let _ = req.respond(resp);
            }
            (Method::Post, "/api/backends") => {
                let resp = self.add_backend(&mut req);
                let _ = req.respond(resp);
            }
            (Method::Delete, "/api/backends") => {
                let name = q.get("name").cloned().unwrap_or_default();
                let config = self.opts.config.clone();
                let r = self.start_job("remove-backend", format!("Rimozione di {name}"), move |repo, _| {
                    repo.lock()?;
                    setup::remove_backend(&config, repo, &name)?;
                    Ok((format!("{name} tolto dalla configurazione"), None))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/apps") => {
                let v = match read_json(&mut req) {
                    Ok(v) => v,
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                let config = self.opts.config.clone();
                let r = self.start_job("apps", "Impostazioni delle applicazioni".into(), move |repo, _| {
                    let keys = ["dropbox_app_key", "onedrive_client_id", "google_client_id", "google_client_secret"];
                    let values: Vec<(&str, String)> = keys
                        .iter()
                        .filter_map(|k| v.get(*k).and_then(Value::as_str).map(|s| (*k, s.to_string())))
                        .collect();
                    let refs: Vec<(&str, &str)> = values.iter().map(|(k, v)| (*k, v.as_str())).collect();
                    setup::set_apps(&config, repo, &refs)?;
                    Ok(("Impostazioni salvate".into(), None))
                });
                let _ = req.respond(r);
            }
            (Method::Post, "/api/unlock") => {
                let all = match read_json(&mut req) {
                    Ok(v) => v.get("all").and_then(Value::as_bool).unwrap_or(false),
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                let r = self.start_job("unlock", "Cancellazione dei lock".into(), move |repo, _| {
                    let removed = repo.break_locks(all);
                    Ok((format!("{} lock cancellati", removed.len()), None))
                });
                let _ = req.respond(r);
            }
            (Method::Delete, "/api/files") => {
                let target = q.get("path").cloned().unwrap_or_default();
                let r = match normalize(&target) {
                    Ok(p) if !p.is_empty() => {
                        // i link ai file eliminati spariscono con loro: un file caricato dopo con lo
                        // stesso nome non deve diventare pubblico per sbaglio
                        let inside = format!("{p}/");
                        let pruned = {
                            let mut shares = lock(&self.shares);
                            let before = shares.len();
                            shares.retain(|s| s.path != p && !s.path.starts_with(&inside));
                            before != shares.len()
                        };
                        if pruned {
                            self.persist();
                        }
                        self.start_job("delete", format!("Eliminazione di {p}"), move |repo, _| {
                            repo.lock()?;
                            let removed = repo.remove(&p)?;
                            if removed.is_empty() {
                                return Err(anyhow!("{p}: niente da eliminare").into());
                            }
                            Ok((format!("{} file eliminati", removed.len()), None))
                        })
                    }
                    _ => error(400, "percorso non valido"),
                };
                let _ = req.respond(r);
            }
            (Method::Post, "/api/mkdir") => {
                let path = match read_json(&mut req) {
                    Ok(v) => v.get("path").and_then(Value::as_str).unwrap_or_default().to_string(),
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                let r = match normalize(&path) {
                    Ok(p) if !p.is_empty() => self.start_job("mkdir", format!("Nuova cartella {p}"), move |repo, _| {
                        repo.lock()?;
                        if repo.is_dir(&p) || repo.index().files.contains_key(&p) {
                            return Err(anyhow!("{p}: esiste già").into());
                        }
                        repo.mkdir(&p)?;
                        Ok((format!("Cartella {p} creata"), None))
                    }),
                    _ => error(400, "nome della cartella non valido"),
                };
                let _ = req.respond(r);
            }
            (Method::Post, "/api/move") => {
                let (from, to) = match read_json(&mut req) {
                    Ok(v) => {
                        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
                        (s("from"), s("to"))
                    }
                    Err(resp) => {
                        let _ = req.respond(resp);
                        return;
                    }
                };
                let r = match (normalize(&from), normalize(&to)) {
                    (Ok(from), Ok(to)) if !from.is_empty() && !to.is_empty() => {
                        let app = self.clone();
                        self.start_job("move", format!("Spostamento di {from} in {to}"), move |repo, _| {
                            repo.lock()?;
                            app.move_entry(repo, &from, &to)?;
                            Ok((format!("{from} spostato in {to}"), None))
                        })
                    }
                    _ => error(400, "percorso non valido"),
                };
                let _ = req.respond(r);
            }
            (Method::Put, "/api/upload") => {
                let r = self.upload(&mut req, q.get("path").cloned().unwrap_or_default());
                let _ = req.respond(r);
            }
            (Method::Get, "/api/download") => {
                self.download(req, q.get("path").cloned().unwrap_or_default());
            }
            (Method::Get, "/api/fileinfo") => {
                let r = self.file_info(q.get("path").cloned().unwrap_or_default());
                let _ = req.respond(r);
            }
            (Method::Post, "/api/shares") => {
                let r = self.share_create(&mut req);
                let _ = req.respond(r);
            }
            (Method::Delete, "/api/shares") => {
                let id = q.get("id").cloned().unwrap_or_default();
                let removed = {
                    let mut shares = lock(&self.shares);
                    let before = shares.len();
                    shares.retain(|s| s.id != id);
                    before != shares.len()
                };
                let r = if removed {
                    self.persist();
                    json_resp(200, &json!({"ok": true}))
                } else {
                    error(404, "link non trovato")
                };
                let _ = req.respond(r);
            }
            _ => {
                let _ = req.respond(error(404, "operazione sconosciuta"));
            }
        }
    }

    fn login(self: &Arc<Self>, req: &mut Request) -> Resp {
        let body = match read_json(req) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let password = body.get("password").and_then(Value::as_str).unwrap_or("").to_string();
        let ok = self.check_password(&password);
        match ok {
            Ok(()) => {
                *lock(&self.failures) = 0;
                let token = random_hex(32);
                lock(&self.sessions).insert(token.clone(), Session { created: Instant::now(), seen: Instant::now() });
                json_resp(200, &json!({"ok": true})).with_header(self.cookie(&token, SESSION_MAX.as_secs()))
            }
            Err((code, msg)) => {
                if code == 401 {
                    // rallenta i tentativi a raffica: 0,5 s, 1 s, 2 s… fino a 10 s
                    let n = {
                        let mut f = lock(&self.failures);
                        *f += 1;
                        *f
                    };
                    thread::sleep(Duration::from_millis((250u64 << n.min(6)).min(10_000)));
                }
                error(code, msg)
            }
        }
    }

    /// Verifica la password; al primo accesso apre il repository.
    fn check_password(self: &Arc<Self>, password: &str) -> Result<(), (u16, String)> {
        if password.is_empty() {
            return Err((401, "password errata".into()));
        }
        let _opening = lock(&self.opening);
        if let Some(kf) = lock(&self.keyfile).as_ref() {
            return if crypto::unlock(kf, password).is_ok() { Ok(()) } else { Err((401, "password errata".into())) };
        }
        let cfg = Config::load(&self.opts.config).map_err(|e| (500, format!("{e:#}")))?;
        match Repo::open(cfg, password) {
            Ok(repo) => {
                *lock(&self.snapshot) = Some(take_snapshot(&repo));
                *lock(&self.keyfile) = Some(repo.keyfile().clone());
                *lock(&self.share_key) = Some(repo.share_key());
                *lock(&self.repo) = Some(repo);
                Ok(())
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("password errata") {
                    Err((401, "password errata".into()))
                } else {
                    Err((500, msg))
                }
            }
        }
    }

    /// Se un altro processo ha salvato un indice più recente (un file copiato nella cartella montata,
    /// un comando), lo rilegge e aggiorna lo stato mostrato. Salta il giro se è in corso
    /// un'operazione (che rilegge da sé) o se nessuno usa l'interfaccia.
    fn watch_index(&self) {
        let active = lock(&self.sessions).values().any(|s| s.seen.elapsed() < WATCH_ACTIVE);
        if !active {
            return;
        }
        let mut guard = match self.repo.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let Some(repo) = guard.as_mut() else { return };
        if repo.holds_lock() {
            return;
        }
        let generation = repo.index().generation;
        match repo.reload() {
            // anche a indice invariato: lo spazio libero può essere stato riletto
            Ok(()) => {
                let _ = generation;
                *lock(&self.snapshot) = Some(take_snapshot(repo));
            }
            Err(e) => eprintln!("attenzione: controllo dell'indice: {e:#}"),
        }
    }

    fn status(&self) -> Resp {
        let job = lock(&self.job).clone();
        let history = lock(&self.history).clone();
        let snapshot = lock(&self.snapshot).clone();
        let busy = job.as_ref().is_some_and(|j| j.state == "running");
        let shares = self.share_views();
        json_resp(200, &json!({ "busy": busy, "job": job, "history": history, "snapshot": snapshot, "shares": shares, "now": now() }))
    }

    /// Sposta (o rinomina) un file o una cartella in `to`, senza mai sovrascrivere niente: cambia solo
    /// l'indice, i frammenti restano dove sono. I link pubblici seguono il file.
    fn move_entry(&self, repo: &mut Repo, from: &str, to: &str) -> Result<()> {
        let is_file = repo.index().files.contains_key(from);
        if !is_file && !repo.is_dir(from) {
            anyhow::bail!("{from}: non presente");
        }
        if to.starts_with(&format!("{from}/")) {
            anyhow::bail!("impossibile spostare {from} dentro sé stessa");
        }
        if repo.index().files.contains_key(to) || repo.is_dir(to) {
            anyhow::bail!("{to}: esiste già, scegli un'altra destinazione");
        }
        if let Some((parent, _)) = to.rsplit_once('/') {
            if !repo.is_dir(parent) {
                anyhow::bail!("{parent}: la cartella di destinazione non esiste");
            }
        }
        repo.rename(from, to)?;
        // la cartella da cui si è tolto l'ultimo elemento resta, vuota (come in un file manager)
        if let Some((parent, _)) = from.rsplit_once('/') {
            if !repo.is_dir(parent) {
                repo.mkdir(parent)?;
            }
        }
        let inside = format!("{from}/");
        let changed = {
            let mut shares = lock(&self.shares);
            let mut changed = false;
            for s in shares.iter_mut() {
                if s.path == from {
                    s.path = to.to_string();
                    changed = true;
                } else if let Some(rest) = s.path.strip_prefix(&inside) {
                    s.path = format!("{to}/{rest}");
                    changed = true;
                }
            }
            changed
        };
        if changed {
            self.persist();
        }
        Ok(())
    }

    /// Come è distribuito un file: per ogni spazio quanti frammenti e quanti byte, contando una volta
    /// sola i blocchi che compaiono più volte nel file. Legge solo l'indice in memoria.
    fn file_info(&self, path: String) -> Resp {
        let path = match normalize(&path) {
            Ok(p) if !p.is_empty() => p,
            _ => return error(400, "percorso non valido"),
        };
        let Some(guard) = self.repo_briefly() else {
            return error(409, "operazione in corso: riprova quando è finita");
        };
        let Some(repo) = guard.as_ref() else {
            return error(409, "repository non aperto");
        };
        let ix = repo.index();
        let Some(f) = ix.files.get(&path) else {
            return error(404, format!("{path}: file non presente"));
        };
        let mut per: std::collections::BTreeMap<&str, (u64, u64)> = std::collections::BTreeMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut geometry: std::collections::BTreeSet<(u8, u8)> = std::collections::BTreeSet::new();
        let mut stored = 0u64;
        for id in &f.chunks {
            if !seen.insert(id.as_str()) {
                continue;
            }
            let Some(c) = ix.chunks.get(id) else { continue };
            geometry.insert((c.k, c.m));
            for loc in &c.shards {
                let e = per.entry(loc.backend.as_str()).or_default();
                e.0 += 1;
                e.1 += c.shard_len;
                stored += c.shard_len;
            }
        }
        let spaces: Vec<Value> =
            per.iter().map(|(name, (shards, bytes))| json!({ "name": name, "shards": shards, "bytes": bytes })).collect();
        let geometry: Vec<Value> = geometry.iter().map(|(k, m)| json!({ "k": k, "m": m })).collect();
        json_resp(
            200,
            &json!({ "path": path, "size": f.size, "mtime": f.mtime, "chunks": f.chunks.len(), "unique_chunks": seen.len(),
                     "stored": stored, "geometry": geometry, "spaces": spaces }),
        )
    }

    /// I link pubblici per la pagina, con il codice (solo a repository aperto). Quelli scaduti
    /// vengono tolti qui.
    fn share_views(&self) -> Vec<Value> {
        let key = *lock(&self.share_key);
        let at = now();
        let pruned = {
            let mut shares = lock(&self.shares);
            let before = shares.len();
            shares.retain(|s| !s.expired(at));
            before != shares.len()
        };
        if pruned {
            self.persist();
        }
        lock(&self.shares)
            .iter()
            .map(|s| {
                let code = key.map(|k| share_code(&k, &s.id).to_hex().to_string());
                json!({ "id": s.id, "path": s.path, "created": s.created, "expires": s.expires,
                        "downloads": s.downloads, "last": s.last, "code": code })
            })
            .collect()
    }

    /// Crea un link pubblico: `{"path": "...", "days": 7}` (`days` null: senza scadenza).
    fn share_create(&self, req: &mut Request) -> Resp {
        let v = match read_json(req) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let path = match normalize(v.get("path").and_then(Value::as_str).unwrap_or_default()) {
            Ok(p) if !p.is_empty() => p,
            _ => return error(400, "percorso non valido"),
        };
        let days = match v.get("days") {
            None | Some(Value::Null) => None,
            Some(d) => match d.as_u64() {
                Some(d) if (1..=SHARE_MAX_DAYS).contains(&d) => Some(d),
                _ => return error(400, format!("la durata va da 1 a {SHARE_MAX_DAYS} giorni, oppure nessuna scadenza")),
            },
        };
        let Some(key) = *lock(&self.share_key) else {
            return error(409, "repository non aperto");
        };
        // l'elenco dei file dall'istantanea: niente attesa se un'operazione occupa il repository
        let exists = lock(&self.snapshot).as_ref().is_some_and(|s| s.files.iter().any(|f| f.path == path));
        if !exists {
            return error(404, format!("{path}: file non presente"));
        }
        let created = now();
        let share = Share {
            id: random_hex(16),
            path,
            created,
            expires: days.map(|d| created + d * 86_400),
            downloads: 0,
            last: None,
        };
        let code = share_code(&key, &share.id).to_hex().to_string();
        let body = json!({ "id": share.id, "path": share.path, "created": share.created, "expires": share.expires, "code": code });
        lock(&self.shares).push(share);
        self.persist();
        json_resp(200, &body)
    }

    /// `GET /s/<codice>`: scarica il file di un link pubblico, senza login. Codice sbagliato, link
    /// scaduto o file non più presente danno la stessa risposta, così non si scopre niente.
    fn public_download(&self, req: Request, code: String) {
        const GONE: &str = "Link non valido o scaduto.";
        let Ok(wanted) = blake3::Hash::from_hex(code.trim_end_matches('/')) else {
            let _ = req.respond(plain(404, GONE));
            return;
        };
        let Some(key) = *lock(&self.share_key) else {
            // dopo un riavvio, finché nessuno accede all'interfaccia il repository resta chiuso
            let _ = req.respond(plain(503, "Il file non è disponibile in questo momento: riprova più tardi."));
            return;
        };
        let at = now();
        // il confronto fra `blake3::Hash` è a tempo costante
        let found = lock(&self.shares).iter().find(|s| !s.expired(at) && share_code(&key, &s.id) == wanted).cloned();
        let Some(share) = found else {
            let _ = req.respond(plain(404, GONE));
            return;
        };
        match self.fetch(&share.path) {
            Ok((file, name)) => {
                if let Some(s) = lock(&self.shares).iter_mut().find(|s| s.id == share.id) {
                    s.downloads += 1;
                    s.last = Some(at);
                }
                self.persist();
                let resp = Response::from_file(file)
                    .with_header(header("Content-Type", "application/octet-stream"))
                    .with_header(header("Content-Disposition", &format!("attachment; filename*=UTF-8''{}", enc_filename(&name))))
                    .with_header(header("Cache-Control", "no-store"))
                    .with_header(header("X-Robots-Tag", "noindex, nofollow"))
                    .with_header(header("Referrer-Policy", "no-referrer"))
                    .with_header(header("X-Content-Type-Options", "nosniff"));
                let _ = req.respond(resp);
            }
            Err((404, _)) => {
                let _ = req.respond(plain(404, GONE));
            }
            Err((409, _)) => {
                let _ = req.respond(plain(503, "Il server è occupato: riprova fra qualche minuto."));
            }
            Err((_, msg)) => {
                eprintln!("attenzione: link pubblico per {}: {msg}", share.path);
                let _ = req.respond(plain(500, "Il file non si può scaricare in questo momento: riprova più tardi."));
            }
        }
    }

    /// Avvia un'operazione in background. `work` riceve il repository e una funzione per l'avanzamento.
    /// Le impostazioni delle app, senza aspettare un'operazione in corso.
    fn apps_config(&self) -> Result<crate::config::AppsConfig, Resp> {
        match self.repo_briefly() {
            Some(g) => g.as_ref().map(|r| r.config().apps.clone()).ok_or_else(|| error(409, "repository non aperto")),
            None => Err(error(409, "c'è un'operazione in corso: riprova quando finisce")),
        }
    }

    /// Il repository, se non c'è un'operazione in corso. Il controllo periodico dell'indice lo tiene
    /// per pochi istanti: in quel caso si aspetta (al massimo 15 s) invece di rispondere "occupato".
    fn repo_briefly(&self) -> Option<MutexGuard<'_, Option<Repo>>> {
        let start = Instant::now();
        loop {
            match self.repo.try_lock() {
                Ok(g) => return Some(g),
                Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
                Err(TryLockError::WouldBlock) => {
                    let job = lock(&self.job).as_ref().is_some_and(|j| j.state == "running");
                    if job || start.elapsed() > Duration::from_secs(15) {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// Comincia il collegamento di un account Dropbox, OneDrive o Google.
    fn link_start(&self, req: &mut Request) -> Resp {
        let v = match read_json(req) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let Some(provider) = v.get("provider").and_then(Value::as_str).and_then(Provider::parse) else {
            return error(400, "servizio sconosciuto");
        };
        let apps = match self.apps_config() {
            Ok(a) => a,
            Err(r) => return r,
        };
        // solo per le prove: indirizzi finti al posto dei provider (mai in produzione)
        let auth_base = v.get("auth_base").and_then(Value::as_str).filter(|_| std::env::var("CLOUDRAID_TEST_AUTH").is_ok());
        match Link::start(provider, &apps, auth_base) {
            Ok(link) => {
                let id = random_hex(12);
                let body = match &link.prompt {
                    LinkPrompt::Device { url, code, expires_in } => {
                        json!({"id": id, "kind": "device", "url": url, "code": code, "expires_in": expires_in})
                    }
                    LinkPrompt::PasteCode { url } => json!({"id": id, "kind": "paste", "url": url}),
                };
                let mut links = lock(&self.links);
                // i collegamenti lasciati a metà scadono dopo mezz'ora
                links.retain(|_, l| l.link.started.elapsed() < Duration::from_secs(1800));
                links.insert(id, PendingLink { link, token: None });
                json_resp(200, &body)
            }
            Err(e) => error(400, format!("{e:#}")),
        }
    }

    /// Controlla un collegamento: per Dropbox con il codice incollato, per gli altri chiedendo al provider.
    fn link_check(&self, req: &mut Request) -> Resp {
        let v = match read_json(req) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let id = v.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        let code = v.get("code").and_then(Value::as_str).map(str::to_string);
        // il controllo può fare una richiesta al provider: senza tenere bloccata la tabella
        let mut pending = match lock(&self.links).remove(&id) {
            Some(p) => p,
            None => return error(404, "collegamento scaduto: ricomincia"),
        };
        if pending.token.is_some() {
            lock(&self.links).insert(id, pending);
            return json_resp(200, &json!({"state": "done"}));
        }
        let result = pending.link.check(code.as_deref());
        let resp = match &result {
            Ok(LinkState::Pending) => json_resp(200, &json!({"state": "pending"})),
            Ok(LinkState::Done(_)) => json_resp(200, &json!({"state": "done"})),
            Err(e) => json_resp(200, &json!({"state": "error", "message": format!("{e:#}")})),
        };
        match result {
            Ok(LinkState::Done(token)) => {
                pending.token = Some(token);
                lock(&self.links).insert(id, pending);
            }
            Ok(LinkState::Pending) => {
                lock(&self.links).insert(id, pending);
            }
            Err(_) => {}
        }
        resp
    }

    /// Aggiunge un backend (operazione in sottofondo: prova di scrittura e lettura compresa).
    fn add_backend(self: &Arc<Self>, req: &mut Request) -> Resp {
        let v = match read_json(req) {
            Ok(v) => v,
            Err(r) => return r,
        };
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
        let name = s("name");
        let kind = s("type");
        let mut secrets: Vec<(String, String)> = Vec::new();
        let kind = match kind.as_str() {
            "local" => {
                let root = local_root();
                let path = s("path");
                if !inside_root(&root, &path) {
                    return error(400, format!("la cartella deve stare dentro {root}"));
                }
                BackendKind::Local { path: path.into() }
            }
            "webdav" => {
                secrets.push(("password".into(), s("password")));
                BackendKind::Webdav { url: s("url"), user: s("user") }
            }
            "s3" => {
                secrets.push(("secret_key".into(), s("secret_key")));
                let region = if s("region").is_empty() { "us-east-1".to_string() } else { s("region") };
                BackendKind::S3 {
                    endpoint: s("endpoint"),
                    region,
                    bucket: s("bucket"),
                    access_key: s("access_key"),
                    prefix: s("prefix"),
                    path_style: v.get("path_style").and_then(Value::as_bool).unwrap_or(true),
                }
            }
            "dropbox" | "onedrive" | "gdrive" => {
                let link_id = s("link_id");
                let token = lock(&self.links).get(&link_id).and_then(|l| l.token.clone());
                let Some(token) = token else {
                    return error(400, "prima collega l'account");
                };
                secrets.push(("refresh_token".into(), token));
                let api_base = Some(s("api_base")).filter(|a| !a.is_empty() && std::env::var("CLOUDRAID_TEST_AUTH").is_ok());
                match kind.as_str() {
                    "dropbox" => BackendKind::Dropbox { folder: s("folder"), api_base },
                    "onedrive" => BackendKind::Onedrive { folder: s("folder"), api_base },
                    _ => BackendKind::Gdrive {
                        folder: if s("folder").is_empty() { "cloudraid".into() } else { s("folder") },
                        folder_id: None,
                        api_base,
                    },
                }
            }
            _ => return error(400, "tipo di spazio sconosciuto"),
        };
        let limit_gb = match s("limit_gb").replace(',', ".").as_str() {
            "" => None,
            t => match t.parse::<f64>() {
                Ok(gb) if gb.is_finite() && gb > 0.0 => Some(gb),
                _ => return error(400, "lo spazio da usare deve essere un numero di GB maggiore di zero, oppure vuoto"),
            },
        };
        let config = self.opts.config.clone();
        let link_id = s("link_id");
        let app = self.clone();
        let label = format!("Aggiunta di {name}");
        self.start_job("add-backend", label, move |repo, _| {
            let nb = NewBackend { config: BackendConfig { name: name.clone(), kind, delay_ms: 0, limit_gb }, secrets };
            setup::add_backend(&config, repo, nb)?;
            lock(&app.links).remove(&link_id);
            Ok((
                format!(
                    "{name} aggiunto e provato. Riceve i frammenti dei file nuovi se è fra i {} spazi con più posto libero, \
                     altrimenti resta di riserva finché gli altri non si riempiono. Con \"Ribilancia\" puoi passargli \
                     anche una parte di quelli esistenti: il resoconto dice se resta di riserva",
                    repo.config().data_shards + repo.config().parity_shards
                ),
                None,
            ))
        })
    }

    fn start_job<F>(self: &Arc<Self>, kind: &str, label: String, work: F) -> Resp
    where
        F: FnOnce(&mut Repo, &dyn Fn(u64, u64)) -> Result<(String, Option<ReportView>), JobError> + Send + 'static,
    {
        let job = {
            let mut cur = lock(&self.job);
            if cur.as_ref().is_some_and(|j| j.state == "running") {
                return error(409, "c'è già un'operazione in corso");
            }
            let job = Job {
                id: random_hex(6),
                kind: kind.into(),
                label,
                started: now(),
                finished: None,
                state: "running".into(),
                message: String::new(),
                done: 0,
                total: 0,
                report: None,
            };
            *cur = Some(job.clone());
            job
        };
        let app = self.clone();
        thread::spawn(move || {
            let mut guard = lock(&app.repo);
            let result = match guard.as_mut() {
                None => Err(JobError::Plain(anyhow!("repository non aperto"))),
                Some(repo) => {
                    let progress = |done: u64, total: u64| {
                        if let Some(j) = lock(&app.job).as_mut() {
                            j.done = done;
                            j.total = total;
                        }
                    };
                    let r = work(repo, &progress);
                    // come la riga di comando: si salva comunque il lavoro fatto, poi si rilascia il lock
                    if let Err(e) = repo.save() {
                        eprintln!("attenzione: salvataggio dell'indice: {e:#}");
                        if let Err(e) = repo.discard() {
                            eprintln!("attenzione: {e:#}");
                        }
                    }
                    repo.unlock();
                    *lock(&app.snapshot) = Some(take_snapshot(repo));
                    r
                }
            };
            drop(guard);
            let finished = {
                let mut cur = lock(&app.job);
                let j = cur.as_mut().expect("operazione in corso");
                j.finished = Some(now());
                match result {
                    Ok((msg, report)) => {
                        j.state = "ok".into();
                        j.message = msg;
                        j.report = report;
                    }
                    Err(JobError::WithReport(msg, report)) => {
                        j.state = "error".into();
                        j.message = msg;
                        j.report = Some(report);
                    }
                    Err(JobError::Plain(e)) => {
                        j.state = "error".into();
                        j.message = format!("{e:#}");
                    }
                }
                j.clone()
            };
            {
                let mut h = lock(&app.history);
                h.insert(0, finished);
                h.truncate(HISTORY_LEN);
            }
            app.persist();
        });
        json_resp(202, &json!({ "job": job }))
    }

    fn upload(self: &Arc<Self>, req: &mut Request, dest: String) -> Resp {
        let dest = match normalize(&dest) {
            Ok(d) if !d.is_empty() => d,
            _ => return error(400, "percorso di destinazione non valido"),
        };
        if lock(&self.job).as_ref().is_some_and(|j| j.state == "running") {
            return error(409, "c'è già un'operazione in corso");
        }
        let tmp = std::env::temp_dir().join(format!("cloudraid-upload-{}", random_hex(8)));
        let received = (|| -> std::io::Result<u64> {
            let mut f = fs::File::create(&tmp)?;
            let n = std::io::copy(req.as_reader(), &mut f)?;
            f.flush()?;
            Ok(n)
        })();
        if let Err(e) = received {
            let _ = fs::remove_file(&tmp);
            return error(400, format!("caricamento interrotto: {e}"));
        }
        let label = format!("Caricamento di {dest}");
        let tmp2 = tmp.clone();
        let resp = self.start_job("upload", label, move |repo, _| {
            let r = (|| {
                repo.lock()?;
                let new = repo.put_file(&tmp2, &dest)?;
                Ok::<_, anyhow::Error>(format!("{dest} caricato ({new} blocchi nuovi)"))
            })();
            let _ = fs::remove_file(&tmp2);
            Ok((r?, None))
        });
        if resp.status_code().0 != 202 {
            let _ = fs::remove_file(&tmp);
        }
        resp
    }

    fn download(&self, req: Request, path: String) {
        match self.fetch(&path) {
            Ok((file, name)) => {
                let resp = Response::from_file(file)
                    .with_header(header("Content-Type", "application/octet-stream"))
                    .with_header(header("Content-Disposition", &format!("attachment; filename*=UTF-8''{}", enc_filename(&name))))
                    .with_header(header("Cache-Control", "no-store"));
                let _ = req.respond(resp);
            }
            Err((code, msg)) => {
                let _ = req.respond(error(code, msg));
            }
        }
    }

    /// Ricostruisce un file in un file temporaneo e lo restituisce aperto (già cancellato dal disco),
    /// con il nome da proporre a chi scarica. Errori: 400 percorso non valido, 404 file non presente,
    /// 409 repository occupato da un'operazione, 500 lettura non riuscita.
    fn fetch(&self, path: &str) -> Result<(fs::File, String), (u16, String)> {
        let path = match normalize(path) {
            Ok(p) if !p.is_empty() => p,
            _ => return Err((400, "percorso non valido".into())),
        };
        let tmp = std::env::temp_dir().join(format!("cloudraid-download-{}", random_hex(8)));
        let result = {
            let Some(guard) = self.repo_briefly() else {
                return Err((409, "operazione in corso: riprova quando è finita".into()));
            };
            match guard.as_ref() {
                None => Err(anyhow!("repository non aperto")),
                Some(repo) => {
                    if !repo.index().files.contains_key(&path) {
                        return Err((404, format!("{path}: file non presente")));
                    }
                    repo.get_file(&path, &tmp, &mut ReadStats::default())
                }
            }
        };
        match result.and_then(|()| fs::File::open(&tmp).map_err(Into::into)) {
            Ok(file) => {
                let _ = fs::remove_file(&tmp); // il file aperto resta leggibile fino alla fine dell'invio
                let name = path.rsplit('/').next().unwrap_or("file").to_string();
                Ok((file, name))
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err((500, format!("{e:#}")))
            }
        }
    }
}

/// Errore di un'operazione, eventualmente con il rapporto dello scrub.
enum JobError {
    Plain(anyhow::Error),
    WithReport(String, ReportView),
}

impl From<anyhow::Error> for JobError {
    fn from(e: anyhow::Error) -> Self {
        JobError::Plain(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cartelle_locali_solo_dentro_la_radice() {
        let root = DEFAULT_LOCAL_ROOT;
        assert_eq!(root, "/mnt/cloudraid/dischi");
        assert!(inside_root(root, "/mnt/cloudraid/dischi/disco1"));
        assert!(inside_root("/mnt/cloudraid/dischi/", "/mnt/cloudraid/dischi/usb/disco2"));
        assert!(!inside_root(root, "/mnt/cloudraid/dischi"));
        assert!(!inside_root(root, "/mnt/cloudraid/dischi/"));
        assert!(!inside_root(root, "/mnt/cloudraid/dischi2/x"));
        assert!(!inside_root(root, "/mnt/cloudraid/archivio/x"));
        assert!(!inside_root(root, "/mnt/cloudraid/dischi/../archivio"));
        assert!(!inside_root(root, "/mnt/cloudraid/dischi/./x"));
        assert!(!inside_root(root, "/srv/cloudraid/disco1"));
    }
}
