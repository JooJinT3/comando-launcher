//! Loader de imagens com cache em disco.
//!
//! O egui_extras baixa cada pôster toda vez que o app abre. Este loader
//! fica na frente dele na fila: primeiro tenta o cache em disco
//! (`<exe>/ComandoLauncher/image_cache/`), e só vai à rede no miss.
//!
//! Captação de capas:
//! - fila com prioridade: capas visíveis na tela furam o prefetch;
//! - fallback de DNS/Cloudflare para `comando1.com` (mesmos IPs da API);
//! - validação do conteúdo (rejeita HTML/erro disfarçado de imagem);
//! - retry em falhas transitórias e URLs TMDB canonicalizadas.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use egui::load::{BytesLoader, BytesPoll, LoadError};
use egui::Context;

const WORKERS: usize = 12;

/// IPs atuais da Cloudflare para comando1.com (fallback quando o DNS
/// local falha/bloqueia, igual ao cliente da API).
const CLOUDFLARE_IPS: [&str; 2] = ["104.21.76.220", "172.67.201.121"];

const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36 ComandoLauncher/0.1";

enum Entry {
    // Bytes é Arc-backed: clone por frame sai de graça (antes era Vec<u8>,
    // que copiava ~80KB por imagem visível a cada frame → travadinhas)
    Ready { bytes: egui::load::Bytes, mime: Option<String> },
    Pending,
    Failed,
}

type SharedMap = Arc<Mutex<HashMap<String, Entry>>>;

struct QueueState {
    high: VecDeque<String>,
    low: VecDeque<String>,
    queued: HashSet<String>,
    high_set: HashSet<String>,
    inflight: HashSet<String>,
}

struct WorkQueue {
    state: Mutex<QueueState>,
    cv: Condvar,
}

impl WorkQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                high: VecDeque::new(),
                low: VecDeque::new(),
                queued: HashSet::new(),
                high_set: HashSet::new(),
                inflight: HashSet::new(),
            }),
            cv: Condvar::new(),
        }
    }

    fn push(&self, uri: String, high: bool) {
        let mut st = self.state.lock().unwrap();
        if st.inflight.contains(&uri) {
            return;
        }
        if st.queued.contains(&uri) {
            if high && !st.high_set.contains(&uri) {
                st.low.retain(|x| x != &uri);
                st.high.push_back(uri.clone());
                st.high_set.insert(uri);
                self.cv.notify_one();
            }
            return;
        }
        st.queued.insert(uri.clone());
        if high {
            st.high_set.insert(uri.clone());
            st.high.push_back(uri);
        } else {
            st.low.push_back(uri);
        }
        self.cv.notify_one();
    }

    fn promote(&self, uri: &str) {
        let mut st = self.state.lock().unwrap();
        if st.queued.contains(uri) && !st.high_set.contains(uri) && !st.inflight.contains(uri) {
            st.low.retain(|x| x != uri);
            st.high.push_back(uri.to_string());
            st.high_set.insert(uri.to_string());
            self.cv.notify_one();
        }
    }

    fn pop(&self) -> String {
        let mut st = self.state.lock().unwrap();
        loop {
            let next = if let Some(u) = st.high.pop_front() {
                st.high_set.remove(&u);
                Some(u)
            } else {
                st.low.pop_front()
            };
            if let Some(u) = next {
                st.queued.remove(&u);
                if st.inflight.insert(u.clone()) {
                    return u;
                }
                continue;
            }
            st = self.cv.wait(st).unwrap();
        }
    }

    fn finish(&self, uri: &str) {
        let mut st = self.state.lock().unwrap();
        st.inflight.remove(uri);
    }

    fn remove(&self, uri: &str) {
        let mut st = self.state.lock().unwrap();
        if st.queued.remove(uri) {
            st.high_set.remove(uri);
            st.high.retain(|x| x != uri);
            st.low.retain(|x| x != uri);
        }
    }

    fn clear(&self) {
        let mut st = self.state.lock().unwrap();
        st.high.clear();
        st.low.clear();
        st.queued.clear();
        st.high_set.clear();
    }
}

pub struct CachedHttpLoader {
    id: &'static str,
    ctx: Context,
    entries: SharedMap,
    dir: PathBuf,
    queue: Arc<WorkQueue>,
    workers_started: OnceLock<()>,
}

impl CachedHttpLoader {
    pub fn new(ctx: Context) -> Self {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("ComandoLauncher/image_cache")))
            .unwrap_or_else(|| PathBuf::from("image_cache"));
        let _ = std::fs::create_dir_all(&dir);
        Self {
            id: "comando-launcher::CachedHttpLoader",
            ctx,
            entries: Arc::new(Mutex::new(HashMap::new())),
            dir,
            queue: Arc::new(WorkQueue::new()),
            workers_started: OnceLock::new(),
        }
    }

    fn key(uri: &str) -> String {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        uri.hash(&mut h);
        format!("{:016x}", h.finish())
    }

    /// TMDB serve o mesmo pôster em vários tamanhos/domínios
    /// (/w92/, /w342/, /w500/, www.themoviedb.org, media.themoviedb.org).
    /// Canonicaliza por faixa de tamanho para compartilhar cache:
    /// cards/thumbnails (<=342) usam /w342/ (compatível com o cache
    /// existente) e a capa grande do detalhe usa /w500/.
    fn canonical(uri: &str) -> String {
        let Some(scheme_end) = uri.find("://") else {
            return uri.to_string();
        };
        let after = &uri[scheme_end + 3..];
        let (authority, rest) = match after.find('/') {
            Some(i) => (&after[..i], &after[i..]),
            None => return uri.to_string(),
        };
        let host = authority
            .rsplit('@')
            .next()
            .unwrap_or(authority)
            .split(':')
            .next()
            .unwrap_or(authority)
            .to_ascii_lowercase();
        let is_tmdb = matches!(
            host.as_str(),
            "image.tmdb.org" | "www.themoviedb.org" | "themoviedb.org" | "media.themoviedb.org"
        );
        if !is_tmdb {
            return uri.to_string();
        }
        let Some(tp) = rest.find("/t/p/") else {
            return format!("https://image.tmdb.org{rest}");
        };
        let after_tp = &rest[tp + 5..];
        let Some(slash) = after_tp.find('/') else {
            return format!("https://image.tmdb.org{rest}");
        };
        let size = &after_tp[..slash];
        let file = &after_tp[slash + 1..];
        let norm_size = tmdb_cache_size(size);
        format!("https://image.tmdb.org/t/p/{norm_size}/{file}")
    }

    fn paths(dir: &PathBuf, uri: &str) -> (PathBuf, PathBuf) {
        let k = Self::key(uri);
        (dir.join(&k), dir.join(format!("{k}.mime")))
    }

    fn start_workers(&self) {
        let _ = self.workers_started.get_or_init(|| {
            let normal = build_client(false);
            let pinned = build_client(true);
            let ctx = self.ctx.clone();
            let dir = self.dir.clone();
            let entries = self.entries.clone();
            let queue = self.queue.clone();
            for _ in 0..WORKERS {
                let ctx = ctx.clone();
                let dir = dir.clone();
                let entries = entries.clone();
                let queue = queue.clone();
                let normal = normal.clone();
                let pinned = pinned.clone();
                std::thread::spawn(move || loop {
                    let uri = queue.pop();
                    let (bpath, mpath) = Self::paths(&dir, &uri);
                    match fetch(&uri, normal.as_ref(), pinned.as_ref()) {
                        Ok((bytes, mime)) => {
                            let _ = std::fs::write(&bpath, &bytes);
                            if let Some(m) = &mime {
                                let _ = std::fs::write(&mpath, m);
                            } else {
                                let _ = std::fs::remove_file(&mpath);
                            }
                            entries.lock().unwrap().insert(
                                uri.clone(),
                                Entry::Ready {
                                    bytes: egui::load::Bytes::from(bytes),
                                    mime,
                                },
                            );
                        }
                        Err(_) => {
                            entries.lock().unwrap().insert(uri.clone(), Entry::Failed);
                        }
                    }
                    queue.finish(&uri);
                    ctx.request_repaint();
                });
            }
        });
    }

    /// Enfileira URIs pro cache sem bloquear — posters do catálogo
    /// entram em background (baixa prioridade) e hits futuros saem de
    /// disco/memória. Idempotente: Ready/Pending/Failed no map ou
    /// arquivo válido em disco → skip.
    pub fn warm(&self, uris: Vec<String>) {
        self.start_workers();
        for u in uris {
            if !u.starts_with("http") {
                continue;
            }
            let canon = Self::canonical(&u);
            {
                let map = self.entries.lock().unwrap();
                if map.contains_key(&canon) {
                    continue;
                }
            }
            let (bpath, _) = Self::paths(&self.dir, &canon);
            if std::fs::metadata(&bpath).is_ok_and(|m| m.len() > 0) {
                continue;
            }
            {
                let mut map = self.entries.lock().unwrap();
                if map.contains_key(&canon) {
                    continue;
                }
                map.insert(canon.clone(), Entry::Pending);
            }
            self.queue.push(canon, false);
        }
    }

    /// true se o download dessa capa já falhou nesta sessão.
    pub fn failed(&self, uri: &str) -> bool {
        let canon = Self::canonical(uri);
        let map = self.entries.lock().unwrap();
        if matches!(map.get(&canon), Some(Entry::Failed)) {
            return true;
        }
        // catálogo guarda w500, cards pedem w342 — ambos compartilham a
        // mesma "capa" para efeito de fallback
        if canon.contains("image.tmdb.org/t/p/w500/") {
            let small = canon.replace("image.tmdb.org/t/p/w500/", "image.tmdb.org/t/p/w342/");
            if matches!(map.get(&small), Some(Entry::Failed)) {
                return true;
            }
        }
        false
    }
}

/// Escolhe o tamanho de cache TMDB (w342 para cards, w500 para detalhe).
fn tmdb_cache_size(size: &str) -> &'static str {
    let digits = size
        .strip_prefix('w')
        .or_else(|| size.strip_prefix('h'))
        .and_then(|rest| {
            let d: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            d.parse::<u32>().ok()
        });
    match digits {
        Some(n) if n <= 342 => "w342",
        _ => "w500",
    }
}

fn build_client(pin: bool) -> Option<reqwest::blocking::Client> {
    let mut b = reqwest::blocking::Client::builder()
        .user_agent(BROWSER_UA)
        .timeout(Duration::from_secs(25))
        .connect_timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::limited(8));
    if pin {
        let addrs: Vec<std::net::SocketAddr> = CLOUDFLARE_IPS
            .iter()
            .filter_map(|ip| format!("{ip}:443").parse().ok())
            .collect();
        if !addrs.is_empty() {
            b = b.resolve_to_addrs("comando1.com", &addrs);
        }
    }
    b.build().ok()
}

fn host_of(uri: &str) -> String {
    let rest = uri.split("://").nth(1).unwrap_or("");
    let authority = rest.split('/').next().unwrap_or("");
    authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase()
}

fn referer_for(host: &str) -> Option<&'static str> {
    if host == "comando1.com" || host == "www.comando1.com" {
        Some("https://comando1.com/")
    } else if host == "i.imgur.com" || host == "imgur.com" {
        Some("https://imgur.com/")
    } else {
        None
    }
}

fn sniff_image_mime(bytes: &[u8]) -> Option<String> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg".into());
    }
    if bytes.len() >= 8
        && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    {
        return Some("image/png".into());
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif".into());
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp".into());
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some("image/bmp".into());
    }
    if bytes.len() >= 4 && bytes[..4] == [0, 0, 1, 0] {
        return Some("image/x-icon".into());
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"avif" || brand == b"avis" {
            return Some("image/avif".into());
        }
        if brand == b"heic" || brand == b"heix" || brand == b"mif1" || brand == b"msf1" {
            return Some("image/heic".into());
        }
    }
    let head = &bytes[..bytes.len().min(512)];
    let trimmed = head
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &head[i..])
        .unwrap_or(head);
    if trimmed.len() >= 4
        && (trimmed[..4].eq_ignore_ascii_case(b"<svg")
            || (trimmed.starts_with(b"<?xml")
                && head.windows(4).any(|w| w.eq_ignore_ascii_case(b"<svg"))))
    {
        return Some("image/svg+xml".into());
    }
    None
}

struct FetchError {
    msg: String,
    retry: bool,
}

impl FetchError {
    fn fatal(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            retry: false,
        }
    }
    fn retryable(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            retry: true,
        }
    }
}

fn fetch(
    uri: &str,
    normal: Option<&reqwest::blocking::Client>,
    pinned: Option<&reqwest::blocking::Client>,
) -> Result<(Vec<u8>, Option<String>), String> {
    let host = host_of(uri);
    let is_site = host == "comando1.com" || host == "www.comando1.com";
    let mut clients: Vec<&reqwest::blocking::Client> = Vec::new();
    // site: IP fixo primeiro (DNS local costuma falhar/bloquear);
    // cliente normal fica como fallback se os IPs mudarem
    if is_site && let Some(p) = pinned {
        clients.push(p);
    }
    if let Some(c) = normal {
        clients.push(c);
    }
    if clients.is_empty() {
        return Err("sem http client".into());
    }
    let mut last = FetchError::fatal("falha ao baixar imagem");
    for round in 0..2 {
        let mut all_retryable = true;
        let mut failures = 0usize;
        for client in &clients {
            match fetch_once(client, uri, &host) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    all_retryable &= e.retry;
                    failures += 1;
                    last = e;
                }
            }
        }
        // nada de repetir 404/HTML: só falhas transitórias de rede/5xx
        if round == 0 && failures > 0 && all_retryable {
            std::thread::sleep(Duration::from_millis(180));
        } else {
            break;
        }
    }
    Err(last.msg)
}

fn fetch_once(
    client: &reqwest::blocking::Client,
    uri: &str,
    host: &str,
) -> Result<(Vec<u8>, Option<String>), FetchError> {
    let mut req = client
        .get(uri)
        .header(
            reqwest::header::ACCEPT,
            "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
        )
        .header(
            reqwest::header::ACCEPT_LANGUAGE,
            "pt-BR,pt;q=0.9,en;q=0.8",
        );
    if let Some(r) = referer_for(host) {
        req = req.header(reqwest::header::REFERER, r);
    }
    let resp = req.send().map_err(|e| FetchError::retryable(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        let msg = format!("HTTP {status}");
        return Err(if status.is_server_error()
            || status.as_u16() == 408
            || status.as_u16() == 429
        {
            FetchError::retryable(msg)
        } else {
            FetchError::fatal(msg)
        });
    }
    if resp.content_length().is_some_and(|n| n > 20 * 1024 * 1024) {
        return Err(FetchError::fatal("imagem grande demais"));
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase());
    if ct
        .as_deref()
        .is_some_and(|c| c.starts_with("text/") || c.contains("html") || c.contains("json"))
    {
        return Err(FetchError::fatal("resposta não é imagem"));
    }
    let bytes = resp
        .bytes()
        .map_err(|e| FetchError::retryable(e.to_string()))?
        .to_vec();
    if bytes.is_empty() {
        return Err(FetchError::fatal("imagem vazia"));
    }
    if bytes.len() > 20 * 1024 * 1024 {
        return Err(FetchError::fatal("imagem grande demais"));
    }
    let sniffed = sniff_image_mime(&bytes);
    let mime = match (sniffed, ct) {
        (Some(m), _) => Some(m),
        (None, Some(c)) if c.starts_with("image/") => Some(c),
        _ => return Err(FetchError::fatal("conteúdo não é imagem")),
    };
    Ok((bytes, mime))
}

fn mime_for_uri(uri: &str) -> Option<String> {
    let path = uri.split('?').next()?;
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    Some(
        match ext.as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "png" => "image/png",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "svg" => "image/svg+xml",
            "bmp" => "image/bmp",
            "avif" => "image/avif",
            _ => return None,
        }
        .to_string(),
    )
}

impl BytesLoader for CachedHttpLoader {
    fn id(&self) -> &str {
        self.id
    }

    fn load(&self, _ctx: &Context, uri: &str) -> egui::load::BytesLoadResult {
        if !uri.starts_with("http://") && !uri.starts_with("https://") {
            return Err(LoadError::NotSupported);
        }
        self.start_workers();
        // canonical: todos os tamanhos/domínios TMDB caem no mesmo entry
        let canon = Self::canonical(uri);
        let uri = canon.as_str();

        // 1) memória
        {
            let map = self.entries.lock().unwrap();
            match map.get(uri) {
                Some(Entry::Ready { bytes, mime }) => {
                    return Ok(BytesPoll::Ready {
                        size: None,
                        bytes: bytes.clone(),
                        mime: mime.clone(),
                    });
                }
                Some(Entry::Pending) => {
                    drop(map);
                    // card visível fura o prefetch em background
                    self.queue.promote(uri);
                    return Ok(BytesPoll::Pending { size: None });
                }
                Some(Entry::Failed) => {
                    return Err(LoadError::Loading("download failed".into()));
                }
                None => {}
            }
        }

        // 2) disco (valida que o arquivo é uma imagem de verdade)
        let (bpath, mpath) = Self::paths(&self.dir, uri);
        if let Ok(bytes) = std::fs::read(&bpath) {
            if !bytes.is_empty() && sniff_image_mime(&bytes).is_some() {
                let mime = std::fs::read_to_string(&mpath)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| mime_for_uri(uri))
                    .or_else(|| sniff_image_mime(&bytes));
                let bytes = egui::load::Bytes::from(bytes);
                self.entries.lock().unwrap().insert(
                    uri.to_string(),
                    Entry::Ready {
                        bytes: bytes.clone(),
                        mime: mime.clone(),
                    },
                );
                return Ok(BytesPoll::Ready {
                    size: None,
                    bytes,
                    mime,
                });
            }
            // arquivo corrompido/HTML salvo por versão antiga → refaz
            let _ = std::fs::remove_file(&bpath);
            let _ = std::fs::remove_file(&mpath);
        }

        // 3) enfileira download (alta prioridade — imagem visível)
        {
            let mut map = self.entries.lock().unwrap();
            if let Some(Entry::Ready { bytes, mime }) = map.get(uri) {
                return Ok(BytesPoll::Ready {
                    size: None,
                    bytes: bytes.clone(),
                    mime: mime.clone(),
                });
            }
            map.insert(uri.to_string(), Entry::Pending);
        }
        self.queue.push(uri.to_string(), true);
        Ok(BytesPoll::Pending { size: None })
    }

    fn forget(&self, uri: &str) {
        let canon = Self::canonical(uri);
        self.entries.lock().unwrap().remove(canon.as_str());
        self.queue.remove(&canon);
        let (bpath, mpath) = Self::paths(&self.dir, &canon);
        let _ = std::fs::remove_file(bpath);
        let _ = std::fs::remove_file(mpath);
    }

    fn forget_all(&self) {
        self.entries.lock().unwrap().clear();
        self.queue.clear();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    fn byte_size(&self) -> usize {
        self.entries
            .lock()
            .unwrap()
            .values()
            .map(|e| match e {
                Entry::Ready { bytes, .. } => bytes.len(),
                _ => 0,
            })
            .sum()
    }
}

// ==================== decode de imagem fora da thread de UI ====================

enum DecodedEntry {
    Ready(std::sync::Arc<egui::ColorImage>),
    Pending,
    Failed,
}

struct DecodeJob {
    uri: String,
    bytes: egui::load::Bytes,
    w: u32,
    h: u32,
}

const DECODE_WORKERS: usize = 4;

/// ImageLoader que decodifica JPEG/PNG em threads separadas.
/// O loader padrão do egui_extras decodifica na thread de UI — num scroll
/// rápido, dezenas de pôsteres decodificam de uma vez e engasgam o app.
pub struct DecodeLoader {
    id: &'static str,
    ctx: Context,
    bytes: Arc<CachedHttpLoader>,
    decoded: Arc<Mutex<HashMap<String, DecodedEntry>>>,
    tx: Mutex<Option<std::sync::mpsc::Sender<DecodeJob>>>,
    workers_started: OnceLock<()>,
}

impl DecodeLoader {
    pub fn new(ctx: Context, bytes: Arc<CachedHttpLoader>) -> Self {
        Self {
            id: "comando-launcher::DecodeLoader",
            ctx,
            bytes,
            decoded: Arc::new(Mutex::new(HashMap::new())),
            tx: Mutex::new(None),
            workers_started: OnceLock::new(),
        }
    }

    fn start_workers(&self) {
        let _ = self.workers_started.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<DecodeJob>();
            *self.tx.lock().unwrap() = Some(tx);
            let rx = Arc::new(Mutex::new(rx));
            let decoded = self.decoded.clone();
            let ctx = self.ctx.clone();
            for _ in 0..DECODE_WORKERS {
                let rx = rx.clone();
                let decoded = decoded.clone();
                let ctx = ctx.clone();
                std::thread::spawn(move || loop {
                    let job = {
                        let guard = rx.lock().unwrap();
                        match guard.recv() {
                            Ok(j) => j,
                            Err(_) => break,
                        }
                    };
                    let res = (|| -> Result<egui::ColorImage, ()> {
                        let raw: &[u8] = &job.bytes;
                        let mut img = image::load_from_memory(raw).map_err(|_| ())?;
                        if job.w > 0 && job.h > 0 {
                            img = img.thumbnail(job.w, job.h);
                        }
                        let rgba = img.to_rgba8();
                        Ok(egui::ColorImage::from_rgba_unmultiplied(
                            [rgba.width() as usize, rgba.height() as usize],
                            &rgba,
                        ))
                    })();
                    match res {
                        Ok(ci) => {
                            decoded.lock().unwrap().insert(
                                job.uri.clone(),
                                DecodedEntry::Ready(Arc::new(ci)),
                            );
                        }
                        Err(_) => {
                            decoded
                                .lock()
                                .unwrap()
                                .insert(job.uri.clone(), DecodedEntry::Failed);
                        }
                    }
                    ctx.request_repaint();
                });
            }
        });
    }
}

/// tamanho alvo em pixels a partir do SizeHint (pontos → px com folga
/// pro zoom de hover e telas hiDPI)
fn decode_target(ctx: &Context, hint: egui::load::SizeHint) -> (u32, u32) {
    let ppd = ctx.pixels_per_point();
    if let egui::load::SizeHint::Size(w, h) = hint {
        (
            (w as f32 * ppd * 1.6) as u32,
            (h as f32 * ppd * 1.6) as u32,
        )
    } else {
        (0, 0) // outros hints: decodifica no tamanho original
    }
}

impl egui::load::ImageLoader for DecodeLoader {
    fn id(&self) -> &str {
        self.id
    }

    fn load(
        &self,
        ctx: &Context,
        uri: &str,
        size_hint: egui::load::SizeHint,
    ) -> egui::load::ImageLoadResult {
        use egui::load::{BytesPoll, ImagePoll, LoadError};
        if !uri.starts_with("http://") && !uri.starts_with("https://") {
            return Err(LoadError::NotSupported);
        }
        self.start_workers();
        {
            let map = self.decoded.lock().unwrap();
            match map.get(uri) {
                Some(DecodedEntry::Ready(img)) => {
                    return Ok(ImagePoll::Ready { image: img.clone() });
                }
                Some(DecodedEntry::Pending) => {
                    return Ok(ImagePoll::Pending { size: None });
                }
                Some(DecodedEntry::Failed) => {
                    return Err(LoadError::Loading("decode failed".into()));
                }
                None => {}
            }
        }
        // bytes via loader compartilhado (memória → disco → rede)
        match self.bytes.load(ctx, uri) {
            Ok(BytesPoll::Ready { bytes, .. }) => {
                let (w, h) = decode_target(ctx, size_hint);
                self.decoded
                    .lock()
                    .unwrap()
                    .insert(uri.to_string(), DecodedEntry::Pending);
                if let Some(tx) = self.tx.lock().unwrap().clone() {
                    let _ = tx.send(DecodeJob {
                        uri: uri.to_string(),
                        bytes,
                        w,
                        h,
                    });
                }
                Ok(ImagePoll::Pending { size: None })
            }
            Ok(BytesPoll::Pending { .. }) => Ok(ImagePoll::Pending { size: None }),
            Err(e) => Err(e),
        }
    }

    fn forget(&self, uri: &str) {
        // remove só o decode — os bytes ficam no cache de disco
        self.decoded.lock().unwrap().remove(uri);
    }

    fn forget_all(&self) {
        self.decoded.lock().unwrap().clear();
    }

    fn byte_size(&self) -> usize {
        self.decoded
            .lock()
            .unwrap()
            .values()
            .map(|e| match e {
                DecodedEntry::Ready(img) => img.size[0] * img.size[1] * 4,
                _ => 0,
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_tmdb_hosts_and_sizes() {
        assert_eq!(
            CachedHttpLoader::canonical("https://image.tmdb.org/t/p/w500/abc.jpg"),
            "https://image.tmdb.org/t/p/w500/abc.jpg"
        );
        assert_eq!(
            CachedHttpLoader::canonical("https://image.tmdb.org/t/p/w342/abc.jpg"),
            "https://image.tmdb.org/t/p/w342/abc.jpg"
        );
        assert_eq!(
            CachedHttpLoader::canonical("https://image.tmdb.org/t/p/w154/abc.jpg"),
            "https://image.tmdb.org/t/p/w342/abc.jpg"
        );
        assert_eq!(
            CachedHttpLoader::canonical("https://www.themoviedb.org/t/p/w500/abc.jpg"),
            "https://image.tmdb.org/t/p/w500/abc.jpg"
        );
        assert_eq!(
            CachedHttpLoader::canonical("https://media.themoviedb.org/t/p/w440_and_h660_face/abc.jpg"),
            "https://image.tmdb.org/t/p/w500/abc.jpg"
        );
        assert_eq!(
            CachedHttpLoader::canonical("https://i.imgur.com/abc.jpg"),
            "https://i.imgur.com/abc.jpg"
        );
    }

    #[test]
    fn sniffs_real_images_and_rejects_html() {
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]).as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest").as_deref(),
            Some("image/png")
        );
        assert_eq!(sniff_image_mime(b"<html>404</html>"), None);
        assert_eq!(sniff_image_mime(b""), None);
    }
}
