use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ListenerOptions, ManagedTorrent,
    Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
};
use tokio::sync::mpsc;

/// magnets do site às vezes usam info-hash em base32
/// ("xt=urn:btih:wedlyosp4...") — o librqbit só aceita hex.
/// Converte base32→hex; se já for hex/outro formato, retorna igual.
fn normalize_magnet(magnet: &str) -> String {
    // catálogo antigo guardou entidades HTML cruas (`&#038;`, `&amp;`) no
    // meio dos magnets — decodifica antes de qualquer coisa
    let decoded = crate::api::html_decode(magnet);
    // saneia: o site tem posts com bytes de controle corrompendo o
    // hash/tracker (\x00 no meio do btih e do domínio do tracker)
    let mut clean: String = decoded.chars().filter(|c| !c.is_control()).collect();
    // tira aspas/espaços nas pontas (posts antigos com href sem aspas)
    let trimmed = clean
        .trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
    if trimmed.len() != clean.len() {
        clean = trimmed.to_string();
    }
    if clean.len() >= 7 && clean.as_bytes()[..7].eq_ignore_ascii_case(b"magnet:") {
        clean.replace_range(..7, "magnet:");
    } else if !clean.starts_with("magnet:") {
        // links http(s) .torrent não têm parâmetros de magnet
        return clean;
    }
    // espaços literais no meio do magnet (dn sem %20 em posts antigos):
    // codifica para não depender da tolerância do parser de URL
    if clean.contains(' ') {
        clean = clean.replace(' ', "%20");
    }
    // processa cada parâmetro &...=... preservando o restante; corrige o
    // valor de "xt" (prefixo urn:btih:/urn:btmh: e hash) e chaves antigas
    let (head, query) = match clean.split_once('?') {
        Some((h, q)) => (Some(h), q),
        None => (None, clean.as_str()),
    };
    let mut out = String::with_capacity(clean.len() + 8);
    if let Some(h) = head {
        out.push_str(h);
        out.push('?');
    }
    let mut wrote = false;
    for seg in query.split('&') {
        if seg.is_empty() {
            continue;
        }
        let fixed = if let Some((key, val)) = seg.split_once('=') {
            if key.eq_ignore_ascii_case("xt") {
                format!("xt={}", normalize_xt(val))
            } else if key.eq_ignore_ascii_case("tr")
                || key.split_once('.').is_some_and(|(k, n)| {
                    k.eq_ignore_ascii_case("tr")
                        && !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                })
            {
                format!("tr={val}")
            } else if key.eq_ignore_ascii_case("dn") {
                format!("dn={val}")
            } else if key.eq_ignore_ascii_case("so") {
                format!("so={val}")
            } else {
                seg.to_string()
            }
        } else if seg.contains("://") {
            // tracker sem "tr=" (posts antigos: "...&udp://tracker...")
            format!("tr={seg}")
        } else {
            seg.to_string()
        };
        if wrote {
            out.push('&');
        }
        out.push_str(&fixed);
        wrote = true;
    }
    out
}

/// normaliza o valor de um parâmetro `xt=` (urn:btih:/urn:btmh:).
fn normalize_xt(val: &str) -> String {
    let lower = val.to_ascii_lowercase();
    if lower.starts_with("urn:btih:") {
        return format!("urn:btih:{}", normalize_btih(&val["urn:btih:".len()..]));
    }
    // typo recorrente no site: "xt=urn3Abtih:..." (3A = ':')
    if lower.starts_with("urn3abtih:") {
        return format!("urn:btih:{}", normalize_btih(&val["urn3abtih:".len()..]));
    }
    if lower.starts_with("urn:btmh:1220") {
        let hash = val["urn:btmh:1220".len()..].trim_end_matches('=');
        if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("urn:btmh:1220{}", hash.to_ascii_lowercase());
        }
        return val.to_string();
    }
    if lower.starts_with("urn:") {
        let rest = &val["urn:".len()..];
        // "xt=urn:<hash>" sem o prefixo "btih:" (BEP-9 exige) — insere
        if !rest.to_ascii_lowercase().starts_with("btih:") && !rest.is_empty() {
            return format!("urn:btih:{}", normalize_btih(rest));
        }
    }
    val.to_string()
}

/// normaliza hash v1: hex minúsculo de 40 chars ou base32 de 32 chars → hex.
/// (librqbit aceita hex maiúsculo/minúsculo, mas padronizar evita
/// duplicatas e problemas com base32; hash inválido passa intacto)
fn normalize_btih(raw: &str) -> String {
    let ih = raw.trim_end_matches('=');
    let low = ih.to_ascii_lowercase();
    if low.len() == 40 && low.bytes().all(|b| b.is_ascii_hexdigit()) {
        return low;
    }
    if low.len() == 32
        && low
            .bytes()
            .all(|b| b.is_ascii_lowercase() || matches!(b, b'2'..=b'7'))
    {
        if let Some(hex) = base32_to_hex(&low) {
            return hex;
        }
    }
    ih.to_string()
}

fn base32_to_hex(s: &str) -> Option<String> {
    const ALPHA: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut bits: u64 = 0;
    let mut nbits = 0u32;
    let mut bytes = Vec::with_capacity(20);
    for c in s.chars() {
        let v = ALPHA.iter().position(|&a| a == c as u8)? as u64;
        bits = (bits << 5) | v;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            bytes.push(((bits >> nbits) & 0xff) as u8);
        }
    }
    if bytes.len() == 20 {
        Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
    } else {
        None
    }
}

type Handle = std::sync::Arc<ManagedTorrent>;
type TorrentId = usize;

#[derive(Debug, Clone)]
pub enum Cmd {
    Add {
        magnet: String,
        name: String,
        poster: Option<String>,
        /// séries entram pausadas: o usuário escolhe os episódios na
        /// página de Downloads e só então manda baixar
        paused: bool,
    },
    Pause(u32),
    Resume(u32),
    Remove(u32, bool), // delete files?
    /// limite global em KB/s — 0 = sem limite
    SetLimits { download_kbps: u32, upload_kbps: u32 },
    /// pasta de destino dos downloads (compartilhada com a thread)
    SetDir(PathBuf),
    /// escolhe quais arquivos do torrent baixar (por índice) — packs de
    /// série baixam só os episódios marcados
    SetOnlyFiles { id: u32, files: Vec<usize> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum DlState {
    Resolving,
    Downloading,
    Seeding,
    Paused,
    Error(String),
}

impl DlState {
    pub fn label(&self) -> String {
        match self {
            DlState::Resolving => "Resolvendo…".into(),
            DlState::Downloading => "Baixando".into(),
            DlState::Seeding => "Semeando".into(),
            DlState::Paused => "Pausado".into(),
            DlState::Error(e) => format!("Erro: {e}"),
        }
    }
}

/// progresso por arquivo dentro do torrent (download "em blocos":
/// cada arquivo tem suas peças baixadas independentemente)
#[derive(Debug, Clone)]
pub struct FileProg {
    pub index: usize,
    pub name: String,
    pub downloaded: u64,
    pub total: u64,
}

impl FileProg {
    pub fn frac(&self) -> f32 {
        if self.total == 0 {
            0.0
        } else {
            (self.downloaded as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadInfo {
    pub id: u32,
    pub name: String,
    pub state: DlState,
    pub progress_bytes: u64,
    pub total_bytes: u64,
    pub downloaded_per_sec: u64,
    pub uploaded_per_sec: u64,
    pub peers: u32,
    pub output_folder: String,
    pub poster: Option<String>,
    pub files: Vec<FileProg>,
}

impl DownloadInfo {
    pub fn progress(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.progress_bytes as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        }
    }
}

pub struct TorrentManager {
    pub cmd_tx: mpsc::UnboundedSender<Cmd>,
    pub rx: std::sync::mpsc::Receiver<Vec<DownloadInfo>>,
    /// pasta atual de destino — a thread lê a cada Add
    pub download_dir: std::sync::Arc<std::sync::RwLock<PathBuf>>,
}

struct Entry {
    ui_id: u32,
    torrent_id: TorrentId,
    handle: Handle,
    fallback_name: String,
    poster: Option<String>,
}

struct AddResult {
    ui_id: u32,
    result: Result<(TorrentId, Handle), String>,
}

pub fn spawn(download_dir: PathBuf) -> TorrentManager {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let (status_tx, rx) = std::sync::mpsc::channel::<Vec<DownloadInfo>>();
    let dir_for_thread = download_dir.clone();
    // pasta de destino compartilhada: o usuário pode trocar na UI e os
    // próximos torrents já caem na pasta nova (sem reiniciar a sessão)
    let cur_dir = std::sync::Arc::new(std::sync::RwLock::new(download_dir));
    let cur_dir_thread = cur_dir.clone();

    std::thread::Builder::new()
        .name("torrent-engine".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("falha ao criar runtime tokio: {e}");
                    return;
                }
            };
            rt.block_on(async move {
                let _ = std::fs::create_dir_all(&dir_for_thread);
                let mut opts = SessionOptions::default();
                // TCP only: TcpAndUtp/UPnP travavam a sessão em algumas
                // redes (uTP instável + SSDP do UPnP sem resposta)
                opts.listen = Some(ListenerOptions::default());
                // peers por torrent: default do librqbit é 128 — 320 dá
                // mais fontes paralelas de peças (download "em blocos")
                opts.peer_limit = Some(320);
                opts.fastresume = true;
                // trackers públicos sempre anunciados: os magnets do site
                // trazem 1-2 trackers udp fracos — sem peers o download
                // trava em 0%. Anunciar em trackers saudáveis resolve.
                // Lista ampla: udp + http, nacionais e internacionais.
                for t in [
                    "udp://tracker.opentrackr.org:1337/announce",
                    "udp://open.stealth.si:80/announce",
                    "udp://tracker.torrent.eu.org:451/announce",
                    "udp://exodus.desync.com:6969/announce",
                    "udp://tracker.moeking.me:6969/announce",
                    "udp://tracker.dler.org:6969/announce",
                    "udp://open.demonii.com:1337/announce",
                    "udp://tracker.tiny-vps.com:6969/announce",
                    "udp://tracker-udp.gbitt.info:80/announce",
                    "udp://opentracker.i2p.rocks:6969/announce",
                    "udp://explodie.org:6969/announce",
                    "udp://tracker1.bt.moack.co.kr:80/announce",
                    "udp://tracker.skyts.net:6969/announce",
                    "udp://tracker.mywaifu.best:6969/announce",
                    "udp://open.acgnxtracker.com:80/announce",
                    "udp://tracker.breizh.pm:6969/announce",
                    "udp://tracker-udp.coppersurfer.tk:6969/announce",
                    "udp://tracker.dump.cl:6969/announce",
                    "udp://tracker.filemail.com:6969/announce",
                    "udp://tracker.leech.ie:1337/announce",
                    "udp://tracker4.itzmx.com:2710/announce",
                    "udp://tr4ck3r.duckdns.org:6969/announce",
                    "udp://open.stealth.si:80/announce",
                    "http://tracker.dler.org:6969/announce",
                    "http://nyaa.tracker.wf:7777/announce",
                    "http://tracker1.itzmx.com:8080/announce",
                    "http://tracker2.itzmx.com:6961/announce",
                    "http://open.acgnxtracker.com:80/announce",
                    "http://tracker.mywaifu.best:6969/announce",
                    "http://tracker.btcake.com:8080/announce",
                    "http://torrentsmd.com:8080/announce",
                    "https://tracker.lilithraws.cf/announce",
                    "https://open.kickasstorrents.to/announce",
                ] {
                    if let Ok(u) = t.parse::<url::Url>() {
                        opts.trackers.insert(u);
                    }
                }
                // persiste a sessão em <exe>/ComandoLauncher/session —
                // os torrents voltam sozinhos depois de reiniciar o app
                // se a pasta de sessão já existir de uma execução anterior,
                // removê-la evita erro de binding de porta (10048) quando
                // o processo anterior ficou com o socket em estado TIME_WAIT
                let session_dir = dir_for_thread
                    .parent()
                    .map(|p| p.join("session"))
                    .unwrap_or_else(|| dir_for_thread.join("session"));
                let _ = std::fs::remove_dir_all(&session_dir); // limpa session antiga
                opts.persistence = Some(SessionPersistenceConfig::Json {
                    folder: Some(session_dir),
                });
                let session = match Session::new_with_opts(dir_for_thread.clone(), opts).await {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("falha ao iniciar sessão torrent: {e:#}");
                        // sem isso a UI ficava em "Resolvendo…" pra sempre
                        let _ = status_tx.send(vec![DownloadInfo {
                            id: 0,
                            name: "Motor de torrent".into(),
                            state: DlState::Error(format!("falha ao iniciar: {e:#}")),
                            progress_bytes: 0,
                            total_bytes: 0,
                            downloaded_per_sec: 0,
                            uploaded_per_sec: 0,
                            peers: 0,
                            output_folder: String::new(),
                            poster: None,
                            files: Vec::new(),
                        }]);
                        return;
                    }
                };

                let (add_tx, mut add_rx) = mpsc::unbounded_channel::<AddResult>();
                let mut entries: Vec<Entry> = Vec::new();
                let mut pending_poster: HashMap<u32, Option<String>> = HashMap::new();
                let mut errors: HashMap<u32, String> = HashMap::new();
                let mut next_ui_id: u32 = 1;
                // ui_id -> (nome, início) enquanto resolve — timeout
                // vira erro visível em vez de "Resolvendo…" eterno
                let mut pending: Vec<(u32, String, Instant)> = Vec::new();

                // torrents restaurados da persistência voltam à UI
                let restored: Vec<(TorrentId, Handle, String)> =
                    session.with_torrents(|it| {
                        it.map(|(tid, h)| {
                            (tid, h.clone(), h.name().unwrap_or_default())
                        })
                        .collect()
                    });
                for (tid, handle, name) in restored {
                    entries.push(Entry {
                        ui_id: next_ui_id,
                        torrent_id: tid,
                        handle,
                        fallback_name: name,
                        poster: None,
                    });
                    next_ui_id += 1;
                }

                let mut tick = tokio::time::interval(Duration::from_millis(800));
                loop {
                    tokio::select! {
                        cmd = cmd_rx.recv() => {
                            let Some(cmd) = cmd else { break };
                            match cmd {
                                Cmd::Add { magnet, name, poster, paused } => {
                                    let ui_id = next_ui_id;
                                    next_ui_id += 1;
                                    pending.push((ui_id, name.clone(), Instant::now()));
                                    pending_poster.insert(ui_id, poster);
                                    let sess = session.clone();
                                    let out_dir = cur_dir_thread
                                        .read()
                                        .map(|g| g.clone())
                                        .unwrap_or_else(|_| dir_for_thread.clone());
                                    let tx = add_tx.clone();
                                    tokio::spawn(async move {
                                        let res = match sess
                                            .add_torrent(
                                                AddTorrent::from_url(normalize_magnet(&magnet)),
                                                Some(AddTorrentOptions {
                                                    output_folder: Some(
                                                        out_dir.to_string_lossy().into_owned(),
                                                    ),
                                                    paused,
                                                    ..Default::default()
                                                }),
                                            )
                                            .await
                                        {
                                            Ok(resp) => match resp {
                                                AddTorrentResponse::Added(id, h)
                                                | AddTorrentResponse::AlreadyManaged(id, h) => {
                                                    Ok((id, h))
                                                }
                                                AddTorrentResponse::ListOnly(_) => {
                                                    Err("torrent sem conteúdo para baixar".into())
                                                }
                                            },
                                            Err(e) => Err(format!("{e:#}")),
                                        };
                                        let _ = tx.send(AddResult { ui_id, result: res });
                                    });
                                }
                                Cmd::Pause(id) => {
                                    if let Some(e) = entries.iter().find(|e| e.ui_id == id) {
                                        let h = e.handle.clone();
                                        let s = session.clone();
                                        tokio::spawn(async move { let _ = s.pause(&h).await; });
                                    }
                                }
                                Cmd::Resume(id) => {
                                    if let Some(e) = entries.iter().find(|e| e.ui_id == id) {
                                        let h = e.handle.clone();
                                        let s = session.clone();
                                        tokio::spawn(async move { let _ = s.unpause(&h).await; });
                                    }
                                }
                                Cmd::SetLimits { download_kbps, upload_kbps } => {
                                    let dl = NonZeroU32::new(download_kbps.saturating_mul(1024));
                                    let ul = NonZeroU32::new(upload_kbps.saturating_mul(1024));
                                    session.ratelimits.set_download_bps(dl);
                                    session.ratelimits.set_upload_bps(ul);
                                }
                                Cmd::SetDir(p) => {
                                    if let Ok(mut g) = cur_dir_thread.write() {
                                        *g = p;
                                    }
                                }
                                Cmd::SetOnlyFiles { id, files } => {
                                    if let Some(e) =
                                        entries.iter().find(|e| e.ui_id == id)
                                    {
                                        let h = e.handle.clone();
                                        let s = session.clone();
                                        let set: std::collections::HashSet<usize> =
                                            files.into_iter().collect();
                                        tokio::spawn(async move {
                                            let _ = s.update_only_files(&h, &set).await;
                                        });
                                    }
                                }
                                Cmd::Remove(id, delete_files) => {
                                    errors.remove(&id);
                                    if let Some(pos) = entries.iter().position(|e| e.ui_id == id) {
                                        let e = entries.remove(pos);
                                        let s = session.clone();
                                        tokio::spawn(async move {
                                            let _ = s
                                                .delete(
                                                    TorrentIdOrHash::Id(e.torrent_id),
                                                    delete_files,
                                                )
                                                .await;
                                        });
                                    }
                                }
                            }
                        }
                        res = add_rx.recv() => {
                            let Some(res) = res else { break };
                            match res.result {
                                Ok((tid, handle)) => {
                                    let name = pending
                                        .iter()
                                        .find(|(id, _, _)| *id == res.ui_id)
                                        .map(|(_, n, _)| n.clone())
                                        .unwrap_or_else(|| handle.name().unwrap_or_default());
                                    pending.retain(|(id, _, _)| *id != res.ui_id);
                                    let poster = pending_poster.remove(&res.ui_id).flatten();
                                    // mesmo torrent já gerenciado → não duplica na UI
                                    if !entries.iter().any(|e| e.torrent_id == tid) {
                                        entries.push(Entry {
                                            ui_id: res.ui_id,
                                            torrent_id: tid,
                                            handle,
                                            fallback_name: name,
                                            poster,
                                        });
                                    }
                                }
                                Err(err) => {
                                    let name = pending
                                        .iter()
                                        .find(|(id, _, _)| *id == res.ui_id)
                                        .map(|(_, n, _)| n.clone())
                                        .unwrap_or_default();
                                    pending.retain(|(id, _, _)| *id != res.ui_id);
                                    errors.insert(res.ui_id, format!("{name}|||{err}"));
                                }
                            }
                        }
                        _ = tick.tick() => {
                            // add pendurado (swarm sem seeders → metadata
                            // nunca chega) vira erro depois de 75s
                            let now = Instant::now();
                            let mut expired = Vec::new();
                            pending.retain(|(id, name, since)| {
                                if now.duration_since(*since) > Duration::from_secs(75) {
                                    expired.push((*id, name.clone()));
                                    false
                                } else {
                                    true
                                }
                            });
                            for (id, name) in expired {
                                errors.insert(
                                    id,
                                    format!(
                                        "{name}|||sem seeders: metadados não encontrados (torrent pode estar morto)"
                                    ),
                                );
                            }
                        }
                    }

                    // snapshot
                    let mut infos: Vec<DownloadInfo> = Vec::new();
                    // erros de add pendentes são reportados via infos com state Error
                    for (ui_id, name, _) in &pending {
                        infos.push(DownloadInfo {
                            id: *ui_id,
                            name: name.clone(),
                            state: DlState::Resolving,
                            progress_bytes: 0,
                            total_bytes: 0,
                            downloaded_per_sec: 0,
                            uploaded_per_sec: 0,
                            peers: 0,
                            output_folder: String::new(),
                            poster: None,
                            files: Vec::new(),
                        });
                    }
                    // erros de add
                    for (ui_id, raw) in &errors {
                        let (name, err) = raw.split_once("|||").unwrap_or((raw.as_str(), "erro"));
                        infos.push(DownloadInfo {
                            id: *ui_id,
                            name: name.to_string(),
                            state: DlState::Error(err.to_string()),
                            progress_bytes: 0,
                            total_bytes: 0,
                            downloaded_per_sec: 0,
                            uploaded_per_sec: 0,
                            peers: 0,
                            output_folder: String::new(),
                            poster: None,
                            files: Vec::new(),
                        });
                    }
                    for e in &entries {
                        let stats = e.handle.stats();
                        // progresso por arquivo: nomes/tamanhos do
                        // metadado + bytes por arquivo do snapshot
                        let files = e
                            .handle
                            .with_metadata(|md| {
                                md.file_infos
                                    .iter()
                                    .enumerate()
                                    .map(|(i, f)| FileProg {
                                        index: i,
                                        name: f
                                            .relative_filename
                                            .to_string_lossy()
                                            .into_owned(),
                                        downloaded: stats
                                            .file_progress
                                            .get(i)
                                            .copied()
                                            .unwrap_or(0),
                                        total: f.len,
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        let live = stats.live.as_ref();
                        let dl = live.map(|l| l.download_speed.as_bytes()).unwrap_or(0);
                        let ul = live.map(|l| l.upload_speed.as_bytes()).unwrap_or(0);
                        let peers = live.map(|l| l.snapshot.peer_stats.live).unwrap_or(0);
                        let state = match &stats.state {
                            TorrentStatsState::Initializing { .. } => DlState::Resolving,
                            TorrentStatsState::Paused => DlState::Paused,
                            TorrentStatsState::Live => {
                                if stats.finished {
                                    DlState::Seeding
                                } else {
                                    DlState::Downloading
                                }
                            }
                            TorrentStatsState::Error => {
                                DlState::Error(stats.error.clone().unwrap_or_default())
                            }
                        };
                        infos.push(DownloadInfo {
                            id: e.ui_id,
                            name: e.handle.name().unwrap_or_else(|| e.fallback_name.clone()),
                            state,
                            progress_bytes: stats.progress_bytes,
                            total_bytes: stats.total_bytes,
                            downloaded_per_sec: dl,
                            uploaded_per_sec: ul,
                            peers,
                            output_folder: e.handle.output_folder().to_string_lossy().into_owned(),
                            poster: e.poster.clone(),
                            files,
                        });
                    }
                    let _ = status_tx.send(infos);
                }
            });
        })
        .expect("spawn torrent thread");

    TorrentManager {
        cmd_tx,
        rx,
        download_dir: cur_dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_magnet_normalizes() {
        let m = "magnet:?xt=urn:btih:wedlyosp4bg2zperso6cdqk3adg5kl7i&dn=Teste&tr=udp://t/announce";
        let out = normalize_magnet(m);
        assert!(out.contains("b106bc3a4fe04dacbc9193bc21c15b00cdd52fe8"), "{out}");
        // hex já válido passa intacto
        let h = "magnet:?xt=urn:btih:d5a7072d253ab61f385d871ac2668166959f713b&dn=x";
        assert_eq!(normalize_magnet(h), h);
    }

    #[test]
    fn magnet_sanitizes_corrupt() {
        // \x00 no meio do hash e do tracker (posts corrompidos do site)
        let m = "magnet:?xt=urn:btih:bc85bf224bb89504cadf1e\u{0}e3dbdb46a140a706e&dn=x&tr=udp://openbitt\u{0}orrent.com/announce";
        let out = normalize_magnet(m);
        assert!(!out.contains('\u{0}'), "{out}");
        assert!(out.contains("btih:bc85bf224bb89504cadf1ee3dbdb46a140a706e"), "{out}");
        assert!(out.contains("openbittorrent.com"), "{out}");
        // xt=urn:<hash> sem "btih:" → insere o prefixo
        let m2 = "magnet:?xt=urn:9bba47ad5a453e32289792019dc240ab05fbc011&dn=x";
        let out2 = normalize_magnet(m2);
        assert!(out2.contains("xt=urn:btih:9bba47ad5a453e32289792019dc240ab05fbc011"), "{out2}");
    }

    #[test]
    fn magnet_repairs_site_variants() {
        let h = "9bba47ad5a453e32289792019dc240ab05fbc011";
        // typo recorrente "urn3Abtih:" (2 posts no catálogo)
        let out = normalize_magnet(&format!("magnet:?xt=urn3Abtih:{h}&dn=x"));
        assert_eq!(out, format!("magnet:?xt=urn:btih:{h}&dn=x"));

        // hex maiúsculo vira minúsculo e chave XT maiúscula é aceita
        let out = normalize_magnet(&format!("MAGNET:?XT=URN:BTIH:{}&DN=x", h.to_uppercase()));
        assert_eq!(out, format!("magnet:?xt=urn:btih:{h}&dn=x"));

        // base32 maiúsculo também converte
        let out = normalize_magnet(
            "magnet:?xt=urn:btih:BJJRXDBYHTRHWR2TY32SM7AUPBMTKK76&dn=x",
        );
        assert_eq!(
            out,
            "magnet:?xt=urn:btih:0a531b8c383ce27b4753c6f5267c147859352bfe&dn=x"
        );

        // entidades HTML de catálogo antigo são decodificadas
        let out = normalize_magnet(&format!(
            "magnet:?xt=urn:btih:{h}&#038;dn=Foo&amp;tr=udp://t/announce"
        ));
        assert_eq!(
            out,
            format!("magnet:?xt=urn:btih:{h}&dn=Foo&tr=udp://t/announce")
        );

        // chaves antigas tr.0/tr.1 e tracker sem "tr=" viram trackers
        let out = normalize_magnet(&format!(
            "magnet:?xt=urn:btih:{h}&tr.0=http://a/announce&udp://b:80/announce"
        ));
        assert_eq!(
            out,
            format!("magnet:?xt=urn:btih:{h}&tr=http://a/announce&tr=udp://b:80/announce")
        );

        // espaços literais (dn sem %20) e aspas nas pontas
        let out = normalize_magnet(&format!(
            " \"magnet:?xt=urn:btih:{h}&dn=Meu Filme\" "
        ));
        assert_eq!(out, format!("magnet:?xt=urn:btih:{h}&dn=Meu%20Filme"));

        // v2 (btmh) preservado e normalizado
        let v2 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let out = normalize_magnet(&format!(
            "magnet:?xt=urn:btih:{h}&xt=URN:BTMH:1220{}",
            v2.to_uppercase()
        ));
        assert_eq!(
            out,
            format!("magnet:?xt=urn:btih:{h}&xt=urn:btmh:1220{v2}")
        );

        // link http .torrent não é alterado
        let http = "https://exemplo.com/file.torrent?token=abc&x=1";
        assert_eq!(normalize_magnet(http), http);
    }

    /// teste de fumaça: adiciona um magnet real e reporta peers/velocidade
    /// por ~50s. MAGNET env var permite testar qualquer link.
    #[ignore = "teste de fumaça manual: usa rede e leva ~50s"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn smoke_download() {
        let magnet = std::env::var("MAGNET").unwrap_or_else(|_| {
            "magnet:?xt=urn:btih:d5a7072d253ab61f385d871ac2668166959f713b&dn=Dead.of.Night.2026.1080p.CAMRip.Dublado.mkv&xl=3204220167&tr=udp%3A%2F%2Ftracker.openbittorrent.com%3A80%2Fannounce&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce".into()
        });
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("rqbit_smoke_{}_{stamp}", std::process::id()));
        let mut opts = SessionOptions::default();
        opts.listen = Some(ListenerOptions::default());
        opts.peer_limit = Some(320);
        opts.fastresume = true;
        let session = Session::new_with_opts(dir.clone(), opts).await.unwrap();
        let resp = session
            .add_torrent(
                AddTorrent::from_url(magnet),
                Some(AddTorrentOptions {
                    output_folder: Some(dir.to_string_lossy().into_owned()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        let handle = match resp {
            AddTorrentResponse::Added(_, h) | AddTorrentResponse::AlreadyManaged(_, h) => h,
            AddTorrentResponse::ListOnly(_) => panic!("list only"),
        };
        for i in 0..25 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let s = handle.stats();
            let live = s.live.as_ref();
            eprintln!(
                "[{:>2}s] state={:?} progress={}/{} peers={:?} dl={:?}B/s name={:?}",
                (i + 1) * 2,
                s.state,
                s.progress_bytes,
                s.total_bytes,
                live.map(|l| l.snapshot.peer_stats.live),
                live.map(|l| l.download_speed.as_bytes()),
                handle.name(),
            );
        }
    }
}
