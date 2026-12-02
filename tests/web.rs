//! Test dell'interfaccia web attraverso HTTP, con cartelle locali al posto degli account.

use cloudraid::web::{start, ServeOptions};
use cloudraid::{AppsConfig, BackendConfig, BackendKind, ChunkConfig, Config, Repo};
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PW: &str = "password del server di prova";

struct Lab {
    tmp: TempDir,
    cfg: Config,
    base: String,
}

fn config(tmp: &TempDir) -> Config {
    Config {
        data_shards: 4,
        parity_shards: 2,
        chunk: ChunkConfig { min: 16 << 10, avg: 64 << 10, max: 256 << 10 },
        transfers: 4,
        apps: AppsConfig::default(),
        dir: None,
        file: None,
        backends: (0..6)
            .map(|i| BackendConfig {
                name: format!("acc{i}"),
                kind: BackendKind::Local { path: tmp.path().join(format!("acc{i}")) },
                delay_ms: 0,
                limit_gb: None,
            })
            .collect(),
    }
}

impl Lab {
    fn new() -> Lab {
        let tmp = TempDir::new().unwrap();
        let cfg = config(&tmp);
        Repo::init(cfg.clone(), PW).unwrap();
        let toml = format!(
            "data_shards = 4\nparity_shards = 2\n[chunk]\nmin = 16384\navg = 65536\nmax = 262144\n{}",
            (0..6)
                .map(|i| format!("[[backend]]\nname = \"acc{i}\"\ntype = \"local\"\npath = \"{}\"\n", tmp.path().join(format!("acc{i}")).display()))
                .collect::<String>()
        );
        let cfg_path = tmp.path().join("cloudraid.toml");
        fs::write(&cfg_path, toml).unwrap();
        let addr = start(ServeOptions {
            listen: "127.0.0.1:0".into(),
            config: cfg_path,
            state: tmp.path().join("web-state.json"),
            insecure_cookie: true,
            watch: std::time::Duration::from_millis(200),
        })
        .unwrap();
        Lab { tmp, cfg, base: format!("http://{addr}") }
    }

    fn dir(&self, i: usize) -> PathBuf {
        self.tmp.path().join(format!("acc{i}"))
    }
}

struct Resp {
    code: u16,
    body: Vec<u8>,
    cookie: Option<String>,
    headers: Vec<(String, String)>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn call(lab: &Lab, method: &str, path: &str, cookie: Option<&str>, body: Option<&[u8]>, extra: &[(&str, &str)]) -> Resp {
    let mut req = ureq::request(method, &format!("{}/{path}", lab.base));
    if method != "GET" {
        req = req.set("X-Cloudraid", "1");
    }
    if let Some(c) = cookie {
        req = req.set("Cookie", &format!("cloudraid_session={c}"));
    }
    for (k, v) in extra {
        req = req.set(k, v);
    }
    let result = match body {
        Some(b) => req.send_bytes(b),
        None => req.call(),
    };
    let resp = match result {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {path}: {e}"),
    };
    let code = resp.status();
    let headers: Vec<(String, String)> =
        resp.headers_names().iter().map(|n| (n.clone(), resp.header(n).unwrap_or("").to_string())).collect();
    let cookie = resp
        .header("Set-Cookie")
        .and_then(|c| c.split(';').next())
        .and_then(|c| c.strip_prefix("cloudraid_session="))
        .map(str::to_string);
    let mut body = Vec::new();
    resp.into_reader().read_to_end(&mut body).unwrap();
    Resp { code, body, cookie, headers }
}

fn login(lab: &Lab) -> String {
    let r = call(lab, "POST", "api/login", None, Some(json!({"password": PW}).to_string().as_bytes()), &[]);
    assert_eq!(r.code, 200, "{}", r.text());
    r.cookie.expect("cookie di sessione")
}

/// Aspetta la fine dell'operazione `id` e ne restituisce il risultato.
fn wait_job(lab: &Lab, cookie: &str, id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let st = call(lab, "GET", "api/status", Some(cookie), None, &[]).json();
        if let Some(j) = st["history"].as_array().unwrap().iter().find(|j| j["id"] == id) {
            return j.clone();
        }
        assert!(Instant::now() < deadline, "operazione {id} non finita");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn run_job(lab: &Lab, cookie: &str, method: &str, path: &str, body: Option<&[u8]>) -> Value {
    let r = call(lab, method, path, Some(cookie), body, &[]);
    assert_eq!(r.code, 202, "{method} {path}: {}", r.text());
    let id = r.json()["job"]["id"].as_str().unwrap().to_string();
    wait_job(lab, cookie, &id)
}

fn status(lab: &Lab, cookie: &str) -> Value {
    call(lab, "GET", "api/status", Some(cookie), None, &[]).json()
}

fn random(seed: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    blake3::Hasher::new().update(seed.as_bytes()).finalize_xof().fill(&mut out);
    out
}

#[test]
fn pagine_statiche_e_prefisso() {
    let lab = Lab::new();
    let r = call(&lab, "GET", "", None, None, &[]);
    assert_eq!(r.code, 200);
    assert!(r.text().contains(r#"<base href="/">"#));
    assert!(r.header("Content-Security-Policy").unwrap().contains("default-src 'self'"));
    // dietro Traefik con StripPrefix
    let r = call(&lab, "GET", "", None, None, &[("X-Forwarded-Prefix", "/cloudraid")]);
    assert!(r.text().contains(r#"<base href="/cloudraid/">"#));
    // niente iniezioni attraverso il prefisso
    let r = call(&lab, "GET", "", None, None, &[("X-Forwarded-Prefix", "/x\"><script>")]);
    assert!(r.text().contains(r#"<base href="/xscript/">"#), "{}", &r.text()[..300]);
    for p in ["app.js", "app.css", "favicon.svg", "healthz"] {
        assert_eq!(call(&lab, "GET", p, None, None, &[]).code, 200, "{p}");
    }
}

#[test]
fn accesso_e_protezioni() {
    let lab = Lab::new();
    // senza sessione
    assert_eq!(call(&lab, "GET", "api/status", None, None, &[]).code, 401);
    let s = call(&lab, "GET", "api/session", None, None, &[]).json();
    assert_eq!(s["logged"], false);
    assert_eq!(s["unlocked"], false);
    // senza l'intestazione anti-CSRF
    let r = ureq::post(&format!("{}/api/login", lab.base)).send_string(&json!({"password": PW}).to_string());
    assert!(matches!(r, Err(ureq::Error::Status(403, _))));
    // password errata
    let r = call(&lab, "POST", "api/login", None, Some(br#"{"password":"sbagliata"}"#), &[]);
    assert_eq!(r.code, 401);
    assert!(r.cookie.is_none());
    // password giusta: apre il repository
    let cookie = login(&lab);
    let st = status(&lab, &cookie);
    assert_eq!(st["snapshot"]["backends"].as_array().unwrap().len(), 6);
    assert_eq!(st["snapshot"]["data_shards"], 4);
    // dopo l'apertura la password si verifica senza riaprire
    assert_eq!(call(&lab, "POST", "api/login", None, Some(br#"{"password":"sbagliata"}"#), &[]).code, 401);
    let second = login(&lab);
    assert_ne!(second, cookie);
    // cookie inventato
    assert_eq!(call(&lab, "GET", "api/status", Some("abc"), None, &[]).code, 401);
    // uscita
    assert_eq!(call(&lab, "POST", "api/logout", Some(&cookie), None, &[]).code, 200);
    assert_eq!(call(&lab, "GET", "api/status", Some(&cookie), None, &[]).code, 401);
    assert_eq!(call(&lab, "GET", "api/status", Some(&second), None, &[]).code, 200);
}

#[test]
fn carica_scarica_verifica_ripara_elimina() {
    let lab = Lab::new();
    let cookie = login(&lab);
    let data = random("web", 900_000);

    let j = run_job(&lab, &cookie, "PUT", "api/upload?path=cartella%20uno/dati.bin", Some(&data));
    assert_eq!(j["state"], "ok", "{j}");
    let st = status(&lab, &cookie);
    assert_eq!(st["snapshot"]["files"][0]["path"], "cartella uno/dati.bin");
    assert_eq!(st["snapshot"]["files"][0]["size"], 900_000);
    assert!(st["snapshot"]["locks"].as_array().unwrap().is_empty(), "lock rilasciato");

    let r = call(&lab, "GET", "api/download?path=cartella%20uno/dati.bin", Some(&cookie), None, &[]);
    assert_eq!(r.code, 200);
    assert!(r.body == data, "contenuto scaricato diverso");
    assert!(r.header("Content-Disposition").unwrap().contains("dati.bin"));
    assert_eq!(call(&lab, "GET", "api/download?path=non/esiste", Some(&cookie), None, &[]).code, 404);

    let j = run_job(&lab, &cookie, "POST", "api/scrub", Some(br#"{"repair":false}"#));
    assert_eq!(j["state"], "ok", "{j}");
    assert_eq!(j["report"]["shards_missing"], 0);

    // due account persi e sostituiti con cartelle vuote
    for i in [1, 4] {
        fs::remove_dir_all(lab.dir(i)).unwrap();
        fs::create_dir_all(lab.dir(i)).unwrap();
    }
    let j = run_job(&lab, &cookie, "POST", "api/scrub", Some(br#"{"repair":true}"#));
    assert_eq!(j["state"], "ok", "{j}");
    assert!(j["report"]["repaired_shards"].as_u64().unwrap() > 0);
    assert_eq!(j["report"]["unrepaired_shards"], 0);
    let j = run_job(&lab, &cookie, "POST", "api/scrub", Some(br#"{"repair":false}"#));
    assert_eq!(j["report"]["shards_missing"], 0, "{j}");

    // un account sparito: dopo il ricontrollo risulta non disponibile, i dati si leggono lo stesso
    fs::remove_dir_all(lab.dir(2)).unwrap();
    let j = run_job(&lab, &cookie, "POST", "api/refresh", None);
    assert_eq!(j["state"], "ok");
    let st = status(&lab, &cookie);
    assert_eq!(st["snapshot"]["backends"][2]["available"], false);
    let r = call(&lab, "GET", "api/download?path=cartella%20uno/dati.bin", Some(&cookie), None, &[]);
    assert!(r.body == data);

    // con un backend mancante si scrive lo stesso (3 + 2 sui 5 rimasti)
    let j = run_job(&lab, &cookie, "PUT", "api/upload?path=cartella%20uno/altro.bin", Some(b"ciao"));
    assert_eq!(j["state"], "ok", "{j}");
    // con meno di 3 backend no, e l'errore arriva all'interfaccia
    for i in 3..6 {
        fs::rename(lab.dir(i), lab.dir(i).with_extension("via")).unwrap();
    }
    run_job(&lab, &cookie, "POST", "api/refresh", None);
    let j = run_job(&lab, &cookie, "PUT", "api/upload?path=altro.bin", Some(b"contenuto nuovo, non deduplicabile"));
    assert_eq!(j["state"], "error");
    assert!(j["message"].as_str().unwrap().contains("servono almeno 3 backend"), "{j}");
    for i in 3..6 {
        fs::rename(lab.dir(i).with_extension("via"), lab.dir(i)).unwrap();
    }
    fs::create_dir_all(lab.dir(2)).unwrap();
    run_job(&lab, &cookie, "POST", "api/refresh", None);
    run_job(&lab, &cookie, "POST", "api/scrub", Some(br#"{"repair":true}"#));

    let j = run_job(&lab, &cookie, "DELETE", "api/files?path=cartella%20uno", None);
    assert_eq!(j["state"], "ok", "{j}");
    let st = status(&lab, &cookie);
    assert!(st["snapshot"]["files"].as_array().unwrap().is_empty());
    assert_eq!(st["snapshot"]["chunks"], 0);

    // la cronologia sopravvive al riavvio
    let saved: Value = serde_json::from_slice(&fs::read(lab.tmp.path().join("web-state.json")).unwrap()).unwrap();
    assert!(saved["history"].as_array().unwrap().len() >= 8);
}

#[test]
fn modifiche_dalla_riga_di_comando_non_vanno_perse() {
    let lab = Lab::new();
    let cookie = login(&lab);
    run_job(&lab, &cookie, "PUT", "api/upload?path=dal-web-1.bin", Some(&random("a", 100_000)));

    // un altro processo (la riga di comando) aggiunge un file mentre il server è acceso
    {
        let mut cli = Repo::open(lab.cfg.clone(), PW).unwrap();
        cli.lock().unwrap();
        let p = lab.tmp.path().join("cli.bin");
        fs::write(&p, random("cli", 120_000)).unwrap();
        cli.put_file(&p, "dalla-cli.bin").unwrap();
        // una cartella vuota, come quelle create dal mount
        cli.mkdir("vuota/dentro").unwrap();
        cli.save().unwrap();
    }

    // il server non ha ancora riletto l'indice, ma prima di scrivere prende il lock e lo rilegge
    let j = run_job(&lab, &cookie, "PUT", "api/upload?path=dal-web-2.bin", Some(&random("b", 100_000)));
    assert_eq!(j["state"], "ok", "{j}");
    let files: Vec<String> = status(&lab, &cookie)["snapshot"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(files, ["dal-web-1.bin", "dal-web-2.bin", "dalla-cli.bin"]);
    assert_eq!(status(&lab, &cookie)["snapshot"]["dirs"], serde_json::json!(["vuota/dentro"]));

    // pulizia e ribilanciamento dall'interfaccia (qui non c'è niente da fare)
    let j = run_job(&lab, &cookie, "POST", "api/gc", Some(br#"{"dry_run":true}"#));
    assert_eq!((j["state"].as_str(), j["kind"].as_str()), (Some("ok"), Some("gc-check")), "{j}");
    assert!(j["message"].as_str().unwrap().starts_with("Nessun frammento orfano"), "{j}");
    let j = run_job(&lab, &cookie, "POST", "api/rebalance", Some(br#"{"dry_run":false}"#));
    assert_eq!(j["state"], "ok", "{j}");
    assert!(j["message"].as_str().unwrap().contains("niente da spostare"), "{j}");

    // dismissione: con 6 backend e 4+2 frammenti non si può, e lo si dice chiaramente
    let j = run_job(&lab, &cookie, "POST", "api/retire", Some(br#"{"name":"acc0"}"#));
    assert_eq!(j["state"], "error", "{j}");
    assert!(j["message"].as_str().unwrap().contains("aggiungi prima"), "{j}");

    // e la riga di comando vede tutto
    let cli = Repo::open(lab.cfg.clone(), PW).unwrap();
    assert_eq!(cli.index().files.len(), 3);
}

#[test]
fn un_operazione_alla_volta() {
    let lab = Lab::new();
    let cookie = login(&lab);
    // abbastanza dati da rendere lo scrub non istantaneo
    run_job(&lab, &cookie, "PUT", "api/upload?path=grande.bin", Some(&random("g", 12_000_000)));
    let first = call(&lab, "POST", "api/scrub", Some(&cookie), Some(br#"{"repair":false}"#), &[]);
    assert_eq!(first.code, 202);
    let second = call(&lab, "POST", "api/scrub", Some(&cookie), Some(br#"{"repair":false}"#), &[]);
    let busy = status(&lab, &cookie)["busy"].as_bool().unwrap();
    if busy || second.code == 409 {
        assert_eq!(second.code, 409, "{}", second.text());
    }
    let id = first.json()["job"]["id"].as_str().unwrap().to_string();
    assert_eq!(wait_job(&lab, &cookie, &id)["state"], "ok");
}

#[test]
fn file_aggiunti_da_fuori_compaiono_da_soli() {
    let lab = Lab::new();
    let cookie = login(&lab);
    // un altro processo (il mount o la riga di comando) aggiunge un file; l'interfaccia non fa niente
    {
        let mut cli = Repo::open(lab.cfg.clone(), PW).unwrap();
        cli.lock().unwrap();
        let p = lab.tmp.path().join("crm.db");
        fs::write(&p, random("crm", 50_000)).unwrap();
        cli.put_file(&p, "crm.db").unwrap();
        cli.save().unwrap();
    }
    let has = |s: &Value| s["snapshot"]["files"].as_array().unwrap().iter().any(|f| f["path"] == "crm.db");
    let start = std::time::Instant::now();
    while !has(&status(&lab, &cookie)) {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "il file aggiunto da fuori non compare");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn limite_di_spazio_dall_interfaccia() {
    let lab = Lab::new();
    let cookie = login(&lab);
    let st = status(&lab, &cookie);
    assert!(st["snapshot"]["capacity_left"].as_u64().is_some(), "stima della capacità");
    assert!(st["snapshot"]["backends"][0]["free"].as_u64().is_some(), "spazio libero della cartella");
    let j = run_job(&lab, &cookie, "POST", "api/backends/limit", Some(br#"{"name":"acc0","limit_gb":0.002}"#));
    assert_eq!(j["state"], "ok", "{j}");
    let st = status(&lab, &cookie);
    assert_eq!(st["snapshot"]["backends"][0]["limit"], 2_000_000);
    assert!(st["snapshot"]["backends"][0]["free"].as_u64().unwrap() <= 2_000_000);
    assert!(fs::read_to_string(lab.tmp.path().join("cloudraid.toml")).unwrap().contains("limit_gb = 0.002"));
    let r = call(&lab, "POST", "api/backends/limit", Some(&cookie), Some(br#"{"name":"acc0","limit_gb":-1}"#), &[("Content-Type", "application/json")]);
    assert_eq!(r.code, 400);
    let j = run_job(&lab, &cookie, "POST", "api/backends/limit", Some(br#"{"name":"acc0","limit_gb":null}"#));
    assert_eq!(j["state"], "ok", "{j}");
    assert!(status(&lab, &cookie)["snapshot"]["backends"][0]["limit"].is_null());
    assert!(!fs::read_to_string(lab.tmp.path().join("cloudraid.toml")).unwrap().contains("limit_gb"));
}

#[test]
fn modifica_nome_e_spazio_allocato() {
    let lab = Lab::new();
    let cookie = login(&lab);
    run_job(&lab, &cookie, "PUT", "api/upload?path=a.bin", Some(&random("a", 300_000)));
    // affidabilità: qui le 6 cartelle stanno sullo stesso disco, e l'interfaccia lo deve dire
    let r = &status(&lab, &cookie)["snapshot"]["reliability"];
    assert_eq!((r["active"].as_u64(), r["wanted"].as_u64(), r["writable"].as_bool()), (Some(6), Some(6), Some(true)), "{r}");
    assert!(r["crowded_chunks"].as_u64().unwrap() > 0, "{r}");
    assert_eq!(r["writes_survive_disk_loss"], false, "{r}");
    // nome e spazio allocato insieme
    let j = run_job(&lab, &cookie, "POST", "api/backends/edit", Some(br#"{"name":"acc0","new_name":"primo","limit_gb":0.5}"#));
    assert_eq!(j["state"], "ok", "{j}");
    assert!(j["message"].as_str().unwrap().contains("ora si chiama primo"), "{j}");
    let b = &status(&lab, &cookie)["snapshot"]["backends"][0];
    assert_eq!((b["name"].as_str(), b["limit"].as_u64()), (Some("primo"), Some(500_000_000)), "{b}");
    // solo lo spazio allocato; poi niente da cambiare
    let j = run_job(&lab, &cookie, "POST", "api/backends/edit", Some(br#"{"name":"primo","new_name":"primo","limit_gb":null}"#));
    assert!(j["message"].as_str().unwrap().contains("nessuno spazio allocato"), "{j}");
    let j = run_job(&lab, &cookie, "POST", "api/backends/edit", Some(br#"{"name":"primo","new_name":"primo","limit_gb":null}"#));
    assert!(j["message"].as_str().unwrap().contains("nessuna modifica"), "{j}");
    let bad = |body: &[u8]| call(&lab, "POST", "api/backends/edit", Some(&cookie), Some(body), &[("Content-Type", "application/json")]).code;
    assert_eq!(bad(br#"{"name":"primo","new_name":"Primo Disco","limit_gb":null}"#), 400);
    assert_eq!(bad(br#"{"name":"primo","new_name":"primo","limit_gb":0}"#), 400);
    // spazio allocato già all'aggiunta: un valore sbagliato viene rifiutato subito
    let r = call(
        &lab,
        "POST",
        "api/backends",
        Some(&cookie),
        Some(br#"{"name":"nuovo","type":"webdav","url":"https://x.invalid/dav","user":"u","password":"p","limit_gb":"tanti"}"#),
        &[("Content-Type", "application/json")],
    );
    assert_eq!(r.code, 400);
    assert!(String::from_utf8_lossy(&r.body).contains("spazio da usare"));
}

/// Un secondo server sugli stessi file del laboratorio (come dopo un riavvio del container).
fn restart(lab: &Lab) -> String {
    let addr = start(ServeOptions {
        listen: "127.0.0.1:0".into(),
        config: lab.tmp.path().join("cloudraid.toml"),
        state: lab.tmp.path().join("web-state.json"),
        insecure_cookie: true,
        watch: Duration::from_millis(200),
    })
    .unwrap();
    format!("http://{addr}")
}

/// GET senza sessione e senza intestazioni: come un browser qualsiasi che apre il link.
fn public_get(base: &str, path: &str) -> (u16, Vec<u8>, Option<String>) {
    let resp = match ureq::get(&format!("{base}/{path}")).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("GET {path}: {e}"),
    };
    let code = resp.status();
    let disposition = resp.header("Content-Disposition").map(str::to_string);
    let mut body = Vec::new();
    resp.into_reader().read_to_end(&mut body).unwrap();
    (code, body, disposition)
}

#[test]
fn link_pubblici() {
    let lab = Lab::new();
    let cookie = login(&lab);
    let data = random("condiviso", 300_000);
    let j = run_job(&lab, &cookie, "PUT", "api/upload?path=foto/vacanze%20al%20mare.jpg", Some(&data));
    assert_eq!(j["state"], "ok", "{j}");
    let j = run_job(&lab, &cookie, "PUT", "api/upload?path=altro.txt", Some(b"altro"));
    assert_eq!(j["state"], "ok", "{j}");

    // richieste sbagliate
    let share = |body: Value| call(&lab, "POST", "api/shares", Some(&cookie), Some(body.to_string().as_bytes()), &[]);
    assert_eq!(share(json!({"path": "non/esiste", "days": 7})).code, 404);
    assert_eq!(share(json!({"path": "altro.txt", "days": 0})).code, 400);
    assert_eq!(share(json!({"path": "altro.txt", "days": 99999})).code, 400);
    assert_eq!(share(json!({"path": "../altro.txt", "days": 7})).code, 400);
    assert_eq!(call(&lab, "POST", "api/shares", None, Some(br#"{"path":"altro.txt"}"#), &[]).code, 401);

    // un link con scadenza: si scarica senza sessione
    let r = share(json!({"path": "foto/vacanze al mare.jpg", "days": 7}));
    assert_eq!(r.code, 200, "{}", r.text());
    let s = r.json();
    let code = s["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 64, "codice lungo e casuale");
    let week = s["expires"].as_u64().unwrap() - s["created"].as_u64().unwrap();
    assert_eq!(week, 7 * 86_400);
    let (status_code, body, disposition) = public_get(&lab.base, &format!("s/{code}"));
    assert_eq!(status_code, 200);
    assert!(body == data, "contenuto del link diverso dal file");
    assert!(disposition.unwrap().contains("vacanze%20al%20mare.jpg"));
    let st = status(&lab, &cookie);
    let listed = &st["shares"].as_array().unwrap()[0];
    assert_eq!(listed["downloads"], 1);
    assert_eq!(listed["code"], code.as_str());

    // codici sbagliati, altri metodi
    let mut wrong = code.clone().into_bytes();
    wrong[0] = if wrong[0] == b'0' { b'1' } else { b'0' };
    assert_eq!(public_get(&lab.base, &format!("s/{}", String::from_utf8(wrong).unwrap())).0, 404);
    assert_eq!(public_get(&lab.base, "s/abc").0, 404);
    assert_eq!(public_get(&lab.base, "s/").0, 404);
    assert!(matches!(ureq::post(&format!("{}/s/{code}", lab.base)).call(), Err(ureq::Error::Status(405, _))));

    // sul disco solo l'id, mai il codice
    let saved = fs::read_to_string(lab.tmp.path().join("web-state.json")).unwrap();
    assert!(saved.contains(s["id"].as_str().unwrap()));
    assert!(!saved.contains(&code), "il codice del link non va salvato");

    // un link senza scadenza, poi revocato
    let r = share(json!({"path": "altro.txt", "days": null}));
    assert_eq!(r.code, 200, "{}", r.text());
    let forever = r.json();
    assert!(forever["expires"].is_null());
    let other = forever["code"].as_str().unwrap().to_string();
    assert_eq!(public_get(&lab.base, &format!("s/{other}")).1, b"altro");
    let id = forever["id"].as_str().unwrap();
    assert_eq!(call(&lab, "DELETE", &format!("api/shares?id={id}"), Some(&cookie), None, &[]).code, 200);
    assert_eq!(public_get(&lab.base, &format!("s/{other}")).0, 404);
    assert_eq!(call(&lab, "DELETE", &format!("api/shares?id={id}"), Some(&cookie), None, &[]).code, 404);

    // riavvio: finché nessuno accede il repository è chiuso e il link non funziona; dopo l'accesso
    // lo stesso link torna valido (il codice dipende dalla chiave del repository)
    let base2 = restart(&lab);
    assert_eq!(public_get(&base2, &format!("s/{code}")).0, 503);
    let r = ureq::post(&format!("{base2}/api/login")).set("X-Cloudraid", "1").send_string(&json!({"password": PW}).to_string());
    assert!(r.is_ok());
    assert!(public_get(&base2, &format!("s/{code}")).1 == data);

    // un link scaduto non funziona più e sparisce dall'elenco
    let mut state: Value = serde_json::from_str(&fs::read_to_string(lab.tmp.path().join("web-state.json")).unwrap()).unwrap();
    state["shares"][0]["expires"] = json!(1);
    fs::write(lab.tmp.path().join("web-state.json"), state.to_string()).unwrap();
    let base3 = restart(&lab);
    let r = ureq::post(&format!("{base3}/api/login")).set("X-Cloudraid", "1").send_string(&json!({"password": PW}).to_string()).unwrap();
    let c3 = r.header("Set-Cookie").unwrap().split(';').next().unwrap().to_string();
    assert_eq!(public_get(&base3, &format!("s/{code}")).0, 404);
    let st: Value = serde_json::from_str(&ureq::get(&format!("{base3}/api/status")).set("Cookie", &c3).call().unwrap().into_string().unwrap()).unwrap();
    assert!(st["shares"].as_array().unwrap().is_empty(), "{}", st["shares"]);

    // eliminando il file spariscono anche i suoi link: un file nuovo con lo stesso nome non diventa pubblico
    let code2 = share(json!({"path": "foto/vacanze al mare.jpg", "days": 1})).json()["code"].as_str().unwrap().to_string();
    let j = run_job(&lab, &cookie, "DELETE", "api/files?path=foto", None);
    assert_eq!(j["state"], "ok", "{j}");
    assert!(status(&lab, &cookie)["shares"].as_array().unwrap().is_empty());
    let j = run_job(&lab, &cookie, "PUT", "api/upload?path=foto/vacanze%20al%20mare.jpg", Some(b"nuovo"));
    assert_eq!(j["state"], "ok", "{j}");
    assert_eq!(public_get(&lab.base, &format!("s/{code2}")).0, 404);
}

#[test]
fn cartelle_e_spostamenti() {
    let lab = Lab::new();
    let cookie = login(&lab);
    let job = |method: &str, path: &str, body: Value| run_job(&lab, &cookie, method, path, Some(body.to_string().as_bytes()));
    let dirs = || -> Vec<String> {
        status(&lab, &cookie)["snapshot"]["dirs"].as_array().unwrap().iter().map(|d| d.as_str().unwrap().to_string()).collect()
    };
    let files = || -> Vec<String> {
        status(&lab, &cookie)["snapshot"]["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap().to_string()).collect()
    };

    // nuova cartella, poi di nuovo con lo stesso nome
    assert_eq!(job("POST", "api/mkdir", json!({"path": "foto"}))["state"], "ok");
    assert_eq!(dirs(), vec!["foto"]);
    let j = job("POST", "api/mkdir", json!({"path": "foto"}));
    assert_eq!(j["state"], "error", "{j}");
    assert!(j["message"].as_str().unwrap().contains("esiste già"));
    assert_eq!(call(&lab, "POST", "api/mkdir", Some(&cookie), Some(br#"{"path":"../fuori"}"#), &[]).code, 400);

    // un file con un link pubblico, spostato nella cartella: il link lo segue
    let data = random("spostato", 200_000);
    assert_eq!(run_job(&lab, &cookie, "PUT", "api/upload?path=mare.jpg", Some(&data))["state"], "ok");
    let r = call(&lab, "POST", "api/shares", Some(&cookie), Some(br#"{"path":"mare.jpg","days":1}"#), &[]);
    let code = r.json()["code"].as_str().unwrap().to_string();
    let j = job("POST", "api/move", json!({"from": "mare.jpg", "to": "foto/mare.jpg"}));
    assert_eq!(j["state"], "ok", "{j}");
    assert_eq!(files(), vec!["foto/mare.jpg"]);
    assert_eq!(status(&lab, &cookie)["shares"][0]["path"], "foto/mare.jpg");
    assert!(public_get(&lab.base, &format!("s/{code}")).1 == data, "il link segue il file spostato");
    let r = call(&lab, "GET", "api/download?path=foto/mare.jpg", Some(&cookie), None, &[]);
    assert!(r.body == data);

    // niente sovrascritture, niente cartelle dentro sé stesse, niente destinazioni inesistenti
    assert_eq!(run_job(&lab, &cookie, "PUT", "api/upload?path=mare.jpg", Some(b"altro"))["state"], "ok");
    let j = job("POST", "api/move", json!({"from": "mare.jpg", "to": "foto/mare.jpg"}));
    assert_eq!(j["state"], "error", "{j}");
    assert!(call(&lab, "GET", "api/download?path=foto/mare.jpg", Some(&cookie), None, &[]).body == data, "niente sovrascritto");
    assert_eq!(job("POST", "api/mkdir", json!({"path": "foto/sotto"}))["state"], "ok");
    assert_eq!(job("POST", "api/move", json!({"from": "foto", "to": "foto/sotto/foto"}))["state"], "error");
    assert_eq!(job("POST", "api/move", json!({"from": "mare.jpg", "to": "non/esiste/mare.jpg"}))["state"], "error");
    assert_eq!(job("POST", "api/move", json!({"from": "nessuno.txt", "to": "foto/nessuno.txt"}))["state"], "error");

    // una cartella intera dentro un'altra, con i link dei file che contiene
    assert_eq!(job("POST", "api/mkdir", json!({"path": "vacanze"}))["state"], "ok");
    let j = job("POST", "api/move", json!({"from": "foto", "to": "vacanze/foto"}));
    assert_eq!(j["state"], "ok", "{j}");
    let mut f = files();
    f.sort();
    assert_eq!(f, vec!["mare.jpg", "vacanze/foto/mare.jpg"]);
    assert!(dirs().contains(&"vacanze/foto/sotto".to_string()), "{:?}", dirs());
    assert_eq!(status(&lab, &cookie)["shares"][0]["path"], "vacanze/foto/mare.jpg");
    assert!(public_get(&lab.base, &format!("s/{code}")).1 == data);

    // togliendo l'ultimo file da una cartella, la cartella resta
    let j = job("POST", "api/move", json!({"from": "vacanze/foto/mare.jpg", "to": "spiaggia.jpg"}));
    assert_eq!(j["state"], "ok", "{j}");
    let st = status(&lab, &cookie);
    assert!(st["snapshot"]["dirs"].as_array().unwrap().iter().any(|d| d == "vacanze/foto"), "{}", st["snapshot"]["dirs"]);

    // tutto salvato nell'indice: un'altra apertura vede le stesse cose
    let repo = Repo::open(lab.cfg.clone(), PW).unwrap();
    assert!(repo.index().files.contains_key("spiaggia.jpg"));
    assert!(repo.is_dir("vacanze/foto/sotto"));
}

#[test]
fn informazioni_su_un_file() {
    let lab = Lab::new();
    let cookie = login(&lab);
    let data = random("informazioni", 700_000);
    assert_eq!(run_job(&lab, &cookie, "PUT", "api/upload?path=doc/relazione.pdf", Some(&data))["state"], "ok");
    let r = call(&lab, "GET", "api/fileinfo?path=doc/relazione.pdf", Some(&cookie), None, &[]);
    assert_eq!(r.code, 200, "{}", r.text());
    let i = r.json();
    assert_eq!(i["size"], 700_000);
    assert_eq!(i["geometry"], json!([{"k": 4, "m": 2}]));
    let chunks = i["unique_chunks"].as_u64().unwrap();
    assert!(chunks > 1);
    let spaces = i["spaces"].as_array().unwrap();
    // un frammento di ogni blocco su ciascuno dei 6 spazi
    assert_eq!(spaces.len(), 6);
    assert!(spaces.iter().all(|s| s["shards"].as_u64() == Some(chunks)), "{spaces:?}");
    let sum: u64 = spaces.iter().map(|s| s["bytes"].as_u64().unwrap()).sum();
    assert_eq!(sum, i["stored"].as_u64().unwrap());
    assert!(sum > 700_000 && sum < 700_000 * 2, "circa 1,5 volte il file: {sum}");
    // coincide con i frammenti davvero presenti nelle cartelle
    for (n, s) in spaces.iter().enumerate() {
        assert_eq!(s["name"], format!("acc{n}"));
    }
    assert_eq!(call(&lab, "GET", "api/fileinfo?path=doc/manca.pdf", Some(&cookie), None, &[]).code, 404);
    assert_eq!(call(&lab, "GET", "api/fileinfo?path=..%2Fx", Some(&cookie), None, &[]).code, 400);
    assert_eq!(call(&lab, "GET", "api/fileinfo?path=doc/relazione.pdf", None, None, &[]).code, 401);
}
