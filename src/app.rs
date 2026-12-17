use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::api::{Api, PostQuery};
use crate::genre;
use crate::{ACCENT, ACCENT_SOFT};
use crate::model::{AudioType, Filters, MagnetLink, Movie, MovieLite, SortMode, KNOWN_GENRES};
use crate::torrent::{Cmd, DlState, DownloadInfo, TorrentManager};

// ---------------- prefs persistidas ----------------

#[derive(Clone, Serialize, Deserialize)]
struct DownloadedRec {
    name: String,
    folder: String,
    size: u64,
    date: String,
    #[serde(default)]
    poster: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Prefs {
    filters: Option<Filters>,
    download_dir: Option<String>,
    favorites: HashMap<u64, Movie>,
    #[serde(default)]
    downloaded: Vec<DownloadedRec>,
    #[serde(default)]
    recent_searches: Vec<String>,
    #[serde(default)]
    watchlist: Vec<u64>,
    /// títulos marcados como "já assistido" — excluídos das
    /// recomendações do "Para você"
    #[serde(default)]
    watched_history: HashSet<u64>,
    /// id do título → vezes que a página de detalhe foi aberta
    /// (base da fileira "Para você" da Home)
    #[serde(default)]
    opened_counts: HashMap<u64, u32>,
    /// query normalizada → vezes buscada (frequência real, não só
    /// recência do recent_searches)
    #[serde(default)]
    search_counts: HashMap<String, u32>,
}

/// pasta base do app: <pasta do exe>/ComandoLauncher
fn app_base_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ComandoLauncher")
}

fn prefs_path() -> PathBuf {
    app_base_dir()
}

fn load_prefs() -> Prefs {
    let p = prefs_path().join("prefs.json");
    let mut prefs: Prefs = std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for m in prefs.favorites.values_mut() {
        m.poster = m.poster.as_deref().and_then(crate::poster::normalize);
    }
    for d in &mut prefs.downloaded {
        d.poster = d.poster.as_deref().and_then(crate::poster::normalize);
    }
    prefs
}

// ---------------- cache de informações básicas (MovieLite) ----------------

const LITE_BLOCK_SIZE: usize = 200; // ~200 filmes por bloco (~10MB)

fn movie_to_lite(m: &Movie) -> MovieLite {
    MovieLite {
        id: m.id,
        title: m.title.clone(),
        title_orig: m.title_orig.clone(),
        year: m.year,
        imdb: m.imdb,
        genres: m.genres.clone(),
        qualities: m.qualities.clone(),
        audio: m.audio,
        is_series: m.is_series,
        date: m.date.clone(),
        link: m.link.clone(),
        // sinopse entra no índice de busca (já normalizada p/ match rápido)
        search_text: m
            .synopsis
            .as_deref()
            .map(|s| norm(s).chars().take(500).collect())
            .unwrap_or_default(),
    }
}

fn load_lite_cache() -> (Vec<MovieLite>, HashMap<u64, usize>) {
    let dir = app_base_dir().join("lite_cache");
    let mut map: HashMap<u64, MovieLite> = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map_or(false, |e| e == "jsonl") {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    for line in content.lines() {
                        if let Ok(m) = serde_json::from_str::<MovieLite>(line) {
                            map.insert(m.id, m);
                        }
                    }
                }
            }
        }
    }
    let mut movies: Vec<MovieLite> = map.into_values().collect();
    movies.sort_by(|a, b| b.date.cmp(&a.date));
    let mut index = HashMap::new();
    for (i, m) in movies.iter().enumerate() {
        index.insert(m.id, i);
    }
    (movies, index)
}

/// estado do bloco lite atual (número do bloco + linhas já escritas)
fn lite_block_state() -> (u32, usize) {
    let dir = app_base_dir().join("lite_cache");
    let mut max_num = 0u32;
    let mut best_path = None;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(num_str) = name
                .strip_prefix("block_")
                .and_then(|s| s.strip_suffix(".jsonl"))
            {
                if let Ok(num) = num_str.parse::<u32>() {
                    if num > max_num {
                        max_num = num;
                        best_path = Some(entry.path());
                    }
                }
            }
        }
    }
    let fill = best_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|c| c.lines().count())
        .unwrap_or(0);
    (max_num, fill)
}

fn load_catalog_jsonl() -> (Vec<Movie>, HashMap<u64, usize>) {
    let dir = app_base_dir();
    let mut map: HashMap<u64, Movie> = HashMap::new();
    // carrega catalog.jsonl principal + partições por ano (catalog_YYYY.jsonl)
    let mut files = vec![dir.join("catalog.jsonl")];
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("catalog_") && name.ends_with(".jsonl") {
                files.push(entry.path());
            }
        }
    }
    for path in files {
        if let Ok(content) = std::fs::read_to_string(&path) {
            for line in content.lines() {
                if let Ok(mut m) = serde_json::from_str::<Movie>(line) {
                    m.poster = m.poster.as_deref().and_then(crate::poster::normalize);
                    map.insert(m.id, m);
                }
            }
        }
    }
    let mut movies: Vec<Movie> = map.into_values().collect();
    movies.sort_by(|a, b| b.date.cmp(&a.date));
    let mut index = HashMap::new();
    for (i, m) in movies.iter().enumerate() {
        index.insert(m.id, i);
    }
    (movies, index)
}

/// compacta catalog_*.jsonl mantendo só a última linha de cada id.
/// append_catalog_jsonl só anexa — sem isso cada sync adiciona ~30k
/// linhas duplicadas e a leitura na abertura fica cada vez mais lenta.
fn compact_catalog_files() {
    let dir = app_base_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.starts_with("catalog_") && name.ends_with(".jsonl")) {
            continue;
        }
        let path = entry.path();
        let Ok(content) = std::fs::read_to_string(&path) else { continue };
        let lines: Vec<&str> = content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        if lines.len() < 500 {
            continue;
        }
        let mut seen = std::collections::HashSet::new();
        let mut keep: Vec<&str> = Vec::with_capacity(lines.len());
        for l in lines.iter().rev() {
            // id é o primeiro campo do json — fast path sem parse completo
            let id = l
                .strip_prefix("{\"id\":")
                .and_then(|s| {
                    s.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>()
                        .parse::<u64>()
                        .ok()
                })
                .or_else(|| {
                    serde_json::from_str::<serde_json::Value>(l)
                        .ok()
                        .and_then(|v| v["id"].as_u64())
                });
            match id {
                Some(i) if !seen.contains(&i) => {
                    seen.insert(i);
                    keep.push(l);
                }
                Some(_) => {}
                None => keep.push(l), // linha inválida: preserva
            }
        }
        keep.reverse();
        // só reescreve se removeu duplicatas de verdade
        if keep.len() * 2 < lines.len() {
            let tmp = path.with_extension("jsonl.tmp");
            if std::fs::write(&tmp, keep.join("\n") + "\n").is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

/// grava um lote de filmes nos catalog_YYYY.jsonl agrupado por ano —
/// 1 open por arquivo em vez de 1 por filme (~100x menos syscalls;
/// antes o upsert fazia open+write por filme na thread da UI)
fn persist_catalog_batch(movies: &[Movie]) {
    use std::io::Write;
    let dir = app_base_dir();
    let _ = std::fs::create_dir_all(&dir);
    let mut by_file: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for m in movies {
        let fname = if let Some(y) = m.year {
            format!("catalog_{y}.jsonl")
        } else {
            "catalog_unknown.jsonl".to_string()
        };
        if let Ok(s) = serde_json::to_string(m) {
            by_file.entry(fname).or_default().push(s);
        }
    }
    for (fname, lines) in by_file {
        let path = dir.join(fname);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            for l in lines {
                let _ = writeln!(f, "{}", l);
            }
        }
    }
}

fn save_prefs(p: &Prefs) {
    let dir = prefs_path();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(s) = serde_json::to_string(p) {
        let _ = std::fs::write(dir.join("prefs.json"), s);
    }
}

// ---------------- background fetch ----------------

enum BgMsg {
    Total { key: u64, total_pages: u32 },
    Page { key: u64, movies: Vec<Movie>, total_pages: u32 },
    Retrying { key: u64, remaining: u32 },
    PageFailed { key: u64 },
    Done {
        key: u64,
        truncated: bool,
        error: Option<String>,
    },
}

fn query_key(f: &Filters) -> String {
    format!(
        "{}|{:?}|{:?}-{:?}|{:.1}|{:?}|{:?}|{}|{:?}",
        f.search, f.genres, f.year_min, f.year_max, f.imdb_min, f.qualities, f.audio,
        f.media_type, f.favorites_only
    )
}

const MAX_PAGES: u32 = 1000; // site tem ~30.3k posts = ~304 páginas; margem de segurança
const FETCH_WORKERS: u32 = 24;
const FAN_PERIOD: f32 = 4.5; // segundos entre trocas automáticas da roleta

/// Busca TODOS os posts do site (sem filtros) para popular o cache completo
fn spawn_fetch_full(api: Arc<Api>, key: u64, tx: std::sync::mpsc::Sender<BgMsg>) {
    std::thread::Builder::new()
        .name("fetch-full".into())
        .spawn(move || {
            let base = PostQuery {
                categories: Vec::new(),
                categories_exclude: Vec::new(),
                search: String::new(),
                page: 1,
            };
            let total_pages = match api.total_pages(&base) {
                Ok(n) => n.min(MAX_PAGES),
                Err(e) => {
                    eprintln!("[WARN] total_pages falhou: {}", e);
                    let _ = tx.send(BgMsg::Done {
                        key,
                        truncated: false,
                        error: Some("Sem conexão com o site do catálogo".into()),
                    });
                    return;
                }
            };

            eprintln!("[INFO] Total de páginas: {}", total_pages);
            let _ = tx.send(BgMsg::Total { key, total_pages });

            // páginas que falharem na 1ª tentativa são retentadas no final
            let failed = std::sync::Mutex::new(Vec::<u32>::new());

            // busca paralela: N workers, cada um pega páginas estrided
            let workers = FETCH_WORKERS.min(total_pages);
            let api_ref = &api;
            let tx_ref = &tx;
            let failed_ref = &failed;
            std::thread::scope(|s| {
                for w in 0..workers {
                    let base = base.clone();
                    s.spawn(move || {
                        let mut page = w + 1;
                        while page <= total_pages {
                            let mut q = base.clone();
                            q.page = page;
                            match api_ref.fetch_page(&q) {
                                Ok(movies) => {
                                    if movies.is_empty() {
                                        break;
                                    }
                                    let _ = tx_ref.send(BgMsg::Page {
                                        key,
                                        movies,
                                        total_pages,
                                    });
                                }
                                Err(e) => {
                                    eprintln!("[WARN] Erro na página {}: {}", page, e);
                                    failed_ref.lock().unwrap().push(page);
                                }
                            }
                            page += workers;
                        }
                    });
                }
            });

            // retry sequencial das páginas que falharam
            let pending: Vec<u32> = std::mem::take(&mut *failed.lock().unwrap());
            if !pending.is_empty() {
                eprintln!("[INFO] Retentando {} páginas que falharam", pending.len());
                let _ = tx.send(BgMsg::Retrying {
                    key,
                    remaining: pending.len() as u32,
                });
                for (i, page) in pending.iter().enumerate() {
                    let mut q = base.clone();
                    q.page = *page;
                    match api.fetch_page(&q) {
                        Ok(movies) => {
                            let _ = tx.send(BgMsg::Page {
                                key,
                                movies,
                                total_pages,
                            });
                        }
                        Err(e) => {
                            eprintln!("[WARN] Retry falhou na página {}: {}", page, e);
                            let _ = tx.send(BgMsg::PageFailed { key });
                        }
                    }
                    if i + 1 < pending.len() {
                        std::thread::sleep(std::time::Duration::from_millis(150));
                    }
                }
            }

            let _ = tx.send(BgMsg::Done {
                key,
                truncated: total_pages >= MAX_PAGES,
                error: None,
            });
        })
        .ok();
}

// ---------------- helpers de filtro ----------------

fn norm(s: &str) -> String {
    // &nbsp; residual do HTML do site virava parte do gênero ("&nbsp;acao")
    let s = s.replace("&nbsp;", " ");
    s.chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' => 'a',
            'é' | 'ê' | 'è' | 'ë' | 'É' | 'Ê' | 'È' | 'Ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
            'ç' | 'Ç' => 'c',
            'ñ' | 'Ñ' => 'n',
            c => c.to_ascii_lowercase(),
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Palavras de conteúdo da sinopse (>=5 letras, sem stopwords PT/EN) —
/// usadas pra medir "sinopse parecida" no "Mais como este".
fn synopsis_words(s: &Option<String>) -> HashSet<String> {
    const STOP: &[&str] = &[
        "sobre", "entre", "depois", "quando", "muito", "para", "como",
        "mais", "menos", "também", "where", "which", "their", "there",
        "with", "from", "that", "this", "have", "been", "they", "them",
        "then", "than", "when", "what", "will", "would", "could",
        "should", "about", "after", "before", "because", "through",
        "against", "other", "some", "such", "only", "also", "into",
        "over", "under", "between", "during", "without",
    ];
    let mut out = HashSet::new();
    if let Some(s) = s {
        for w in s
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 5)
        {
            if !STOP.contains(&w) {
                out.insert(w.to_string());
            }
        }
    }
    out
}

/// dias desde a época juliana (algoritmo civil de Hinnant — sem chrono)
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// `m.date` ("YYYY-MM-DD…") lançado há menos de ~4 meses → badge "NOVO"
fn is_recent_date(date: &str) -> bool {
    let b = date.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let p = |r: std::ops::Range<usize>| date.get(r).and_then(|s| s.parse::<i64>().ok());
    let (Some(y), Some(mo), Some(d)) = (p(0..4), p(5..7), p(8..10)) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64 / 86400)
        .unwrap_or(0);
    now - days_from_civil(y, mo, d) < 120
}

/// Chip de filtro rápido da Home: 1 = ano >= 2020, 2 = IMDb >= 8.0.
fn home_chip_match(m: &Movie, chip: u8) -> bool {
    match chip {
        1 => m.year.map(|y| y >= 2020).unwrap_or(false),
        2 => m.imdb.map(|r| r >= 8.0).unwrap_or(false),
        _ => true,
    }
}

/// Dobra um char como `norm` faz (acento→base, minúscula) — mantém o
/// match de busca funcionando em títulos acentuados.
fn fold_char(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' => 'a',
        'é' | 'ê' | 'è' | 'ë' | 'É' | 'Ê' | 'È' | 'Ë' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
        'ç' | 'Ç' => 'c',
        'ñ' | 'Ñ' => 'n',
        c => c.to_ascii_lowercase(),
    }
}

/// Termos da busca já dobrados (mesma normalização de `norm`).
fn search_terms(q: &str) -> Vec<String> {
    norm(q).split_whitespace().map(str::to_string).collect()
}

/// Intervalos [start,end) em CHARS do título que casam com algum
/// termo da busca (termos já dobrados por `search_terms`). O título é
/// dobrado char a char com mapa de posições — espaços colapsados como
/// em `norm`, então "Ação" casa com a busca "acao".
fn hl_char_ranges(title: &str, terms: &[String]) -> Vec<(usize, usize)> {
    let chars: Vec<char> = title.chars().collect();
    let mut folded: Vec<char> = Vec::with_capacity(chars.len());
    let mut map: Vec<usize> = Vec::with_capacity(chars.len());
    let mut prev_space = true;
    for (ci, &c) in chars.iter().enumerate() {
        let f = fold_char(c);
        if f.is_whitespace() {
            if !prev_space {
                folded.push(' ');
                map.push(ci);
            }
            prev_space = true;
        } else {
            folded.push(f);
            map.push(ci);
            prev_space = false;
        }
    }
    if folded.last() == Some(&' ') {
        folded.pop();
        map.pop();
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for t in terms {
        let tc: Vec<char> = t.chars().collect();
        if tc.is_empty() || folded.len() < tc.len() {
            continue;
        }
        for i in 0..=(folded.len() - tc.len()) {
            if folded[i..i + tc.len()] == tc[..] {
                ranges.push((map[i], map[i + tc.len() - 1] + 1));
            }
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for r in ranges {
        match merged.last_mut() {
            Some(l) if r.0 <= l.1 => l.1 = l.1.max(r.1),
            _ => merged.push(r),
        }
    }
    merged
}

/// LayoutJob do título com os trechos da busca destacados em `hi`.
fn hl_layout_job(
    text: &str,
    terms: &[String],
    size: f32,
    base: egui::Color32,
    hi: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let font = egui::FontId::proportional(size);
    let ranges = hl_char_ranges(text, terms);
    let mut ri = 0usize;
    let mut buf = String::new();
    let mut buf_hi = false;
    let mut started = false;
    for (ci, ch) in text.chars().enumerate() {
        while ri < ranges.len() && ci >= ranges[ri].1 {
            ri += 1;
        }
        let is_hi = ri < ranges.len() && ci >= ranges[ri].0;
        if started && is_hi != buf_hi {
            job.append(
                &buf,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: if buf_hi { hi } else { base },
                    ..Default::default()
                },
            );
            buf.clear();
        }
        if !started {
            buf_hi = is_hi;
            started = true;
        }
        buf.push(ch);
    }
    if !buf.is_empty() {
        job.append(
            &buf,
            0.0,
            egui::TextFormat {
                font_id: font,
                color: if buf_hi { hi } else { base },
                ..Default::default()
            },
        );
    }
    job
}

/// Normaliza gêneros para uma forma canônica (sinônimos unificados)
/// Heurística anime: marcado como anime/mangá nos gêneros, título
/// original com caracteres japoneses/coreanos, áudio japonês, ou
/// sinopse citando anime/mangá.
/// Tags de gênero que só existem em animação asiática (demografias +
/// tropos) — auto-suficientes, não aparecem em live-action.
const ANIME_TAGS: &[&str] = &[
    "anime", "mang", "japones", "shounen", "shonen", "shounem", "shoujo",
    "seinen", "josei", "kodomo", "isekai", "mecha", "yaoi", "yuri",
    "donghua", "manhwa", "manhua", "webtoon",
];

/// Títulos famosos de anime (PT/EN) — fallback quando os metadados
/// do post não trazem sinal nenhum de origem asiática.
const ANIME_TITLES: &[&str] = &[
    "naruto", "one piece", "dragon ball", "dbz", "demon slayer", "kimetsu",
    "jujutsu", "attack on titan", "shingeki", "my hero academia", "bnha",
    "chainsaw man", "spy x family", "frieren", "solo leveling", "sousou",
    "tower of god", "blue lock", "haikyuu", "hunter x hunter", "death note",
    "fullmetal alchemist", "berserk", "tokyo ghoul", "vinland", "vinlândia",
    "made in abyss", "oshi no ko", "dandadan", "dan da dan", "one punch man",
    "mob psycho", "grand blue", "delicious in dungeon", "sailor moon",
    "cardcaptor", "inuyasha", "bleach", "fairy tail", "black clover",
    "jojo", "jojo's", "jojos", "cowboy bebop", "samurai champloo",
    "neon genesis", "evangelion", "ghibli", "ghibli", "studio ghibli",
    "your name", "kiminano", "a silent voice", "koe no katachi",
    "spirited away", "sen to chihiro", "totoro", "howl", "mononoke",
    "dungeon meshi", "delicious in dungeon", "ranking of kings", "ranking dos reis",
    "apothecary", "kusuriya", "hell's paradise", "jigokuraku",
    "durarara", "mob psycho", "dorohedoro", "ping pong",
];

/// Itera as partes de gênero de um título — o site retorna strings
/// compostas ("acao | animacao", "animacao / drama") no cache antigo
/// e às vezes no novo; cada parte separada por , | / é um gênero real.
fn genre_parts(m: &Movie) -> impl Iterator<Item = &str> {
    m.genres.iter().flat_map(|g| g.split([',', '|', '/']))
}

fn is_anime(m: &Movie) -> bool {
    // live-action com nome de anime famoso ("ONE PIECE: A Série" da
    // Netflix) e versões LEGO não são anime
    let title_all = format!(
        "{} {}",
        m.title.to_lowercase(),
        m.title_orig.as_deref().unwrap_or("").to_lowercase()
    );
    if title_all.contains("live-action")
        || title_all.contains("live action")
        || title_all.contains("lego")
    {
        return false;
    }
    for g in genre_parts(m) {
        let n = norm(g);
        if ANIME_TAGS.iter().any(|t| n.contains(t)) {
            return true;
        }
    }
    if ANIME_TITLES
        .iter()
        .any(|t| title_all.contains(t))
    {
        return true;
    }
    // live-action asiático (filme coreano/japonês/chinês) NÃO é anime:
    // exige sinal asiático E sinal de animação ao mesmo tempo
    let mut asian = false;
    if let Some(t) = &m.title_orig {
        if t.chars().any(|c| {
            ('\u{3040}'..='\u{30ff}').contains(&c) || ('\u{4e00}'..='\u{9fff}').contains(&c)
        }) {
            asian = true;
        }
    }
    if let Some(l) = &m.language {
        let ln = norm(l);
        if ln.contains("japon") || ln.contains("coreano") || ln.contains("chines") {
            asian = true;
        }
    }
    if let Some(s) = &m.synopsis {
        let sn = norm(s);
        if sn.contains(" anime ") || sn.contains("manga") || sn.contains("mangá") {
            asian = true;
        }
    }
    if !asian {
        return false;
    }
    // sinal de animação: tag animacao/animation nos gêneros
    genre_parts(m).any(|g| {
        let n = norm(g).replace('-', " ");
        n == "animacao" || n == "animation" || n == "desenho"
    })
}

/// Extrai (nome-base, nº da temporada) de títulos de série.
/// "Westworld 2ª Temporada" → ("westworld", Some(2))
/// "Fariña: Cocaine Coast 1ª Temporada Completa" → ("farina: cocaine coast", Some(1))
/// "Rick e Morty" → ("rick e morty", None)
fn series_key(title: &str) -> (String, Option<u8>) {
    use std::sync::LazyLock;
    // multi-temporada: "1ª a 9ª Temporada", "1ª,2ª,3ª Temporada", "1 a 3 Temporada"
    static RE_MULTI: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:\d+\s*[ªº°]?\s*(?:,|a|e|-)\s*)+\d+\s*[ªº°]?\s*temporadas?(?:\s+complet[ao]s?)?").unwrap()
    });
    // série completa/box: "Todas Temporadas", "Box Todos Episódios",
    // "Série Completa", "Complete Series 1-6"
    static RE_ALL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"todas?\s*(?:as?\s*)?temporadas?|box\s+(?:com\s+)?todos?\s+epis[oó]dios?|todos?\s+epis[oó]dios?|s[eé]rie\s+completa|complete\s+series(?:\s*\d+\s*[-–]\s*\d+)?|series\s+complete",
        )
        .unwrap()
    });
    // temporada única: "2ª Temporada", "Temporada 2", "2ª Temporada Completa"
    static RE_SINGLE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(\d+)\s*[ªº°]?\s*temporadas?(?:\s+(?:completa|completo|complete))?|temporadas?\s*(\d+)",
        )
        .unwrap()
    });
    let t = norm(title);
    // ordem importa: range/lista primeiro, depois "todas", depois única
    for (re, season) in [
        (&*RE_MULTI, Some(u8::MAX)),
        (&*RE_ALL, Some(u8::MAX)),
        (&*RE_SINGLE, None),
    ] {
        if let Some(c) = re.captures(&t) {
            let sn = if season.is_some() {
                Some(u8::MAX)
            } else {
                c.get(1)
                    .or_else(|| c.get(2))
                    .and_then(|m| m.as_str().parse::<u8>().ok())
            };
            let m = c.get(0).unwrap();
            let mut base = format!("{} {}", &t[..m.start()], &t[m.end()..]);
            base = base.split_whitespace().collect::<Vec<_>>().join(" ");
            let base = base
                .trim_matches(|ch| ch == '-' || ch == ':' || ch == ' ')
                .to_string();
            return (strip_tech_suffix(&base), sn);
        }
    }
    (strip_tech_suffix(&t), None)
}

/// Remove descritores técnicos do fim do título — cada post traz
/// sufixos diferentes ("720p Dublado", "BDRip Bluray") e sem isso
/// a mesma série não agrupava as temporadas.
fn strip_tech_suffix(base: &str) -> String {
    let mut toks: Vec<&str> = base.split_whitespace().collect();
    while let Some(last) = toks.last() {
        let clean: String = last.chars().filter(|c| c.is_alphanumeric()).collect();
        if TECH_SUFFIX.contains(&clean.to_lowercase().as_str()) {
            toks.pop();
        } else {
            break;
        }
    }
    toks.join(" ")
}

/// Palavras técnicas que aparecem no fim de títulos de série e não fazem
/// parte do nome da série (qualidade, áudio, formato, "completa").
const TECH_SUFFIX: &[&str] = &[
    "480p", "720p", "1080p", "1440p", "2160p", "4k", "uhd", "hd", "sd",
    "bluray", "bdrip", "brrip", "webrip", "webdl", "hdtv", "dvdrip",
    "remux", "dublado", "legendado", "legendada", "dual", "completa",
    "completo", "complete", "xtreme", "extended", "uncut", "remastered",
    "latino",
];

/// Dica de sub-gênero por título famoso de anime — os posts do site
/// quase não trazem demografia/tropo nos gêneros (quase tudo é
/// "animacao/acao/aventura"), então o título injeta keywords de
/// classificação. Retorna texto já normalizado para text_hay.
fn anime_hint(title: &str) -> Option<&'static str> {
    let t = norm(title);
    // keywords alinhadas às regras de anime-série (taxonomia MAL)
    const H: &[(&str, &str)] = &[
        // demografias MAL: shounen
        ("naruto", " shounen acao aventura battle guerreiro "),
        ("boruto", " shounen acao battle "),
        ("one piece", " shounen acao aventura "),
        ("dragon ball", " shounen acao batalha "),
        ("hunter x hunter", " shounen acao battle "),
        ("fullmetal", " shounen acao batalha "),
        ("black clover", " shounen fantasia magia "),
        ("fairy tail", " shounen fantasia magia comedia "),
        ("inuyasha", " shounen fantasia romance "),
        ("bleach", " shounen sobrenatural acao "),
        ("jojo", " shounen acao battle "),
        ("jujutsu", " shounen sobrenatural maldito "),
        ("demon slayer", " shounen sobrenatural acao "),
        ("kimetsu", " shounen sobrenatural acao "),
        ("cavaleiros do zodiaco", " shounen fantasia batalha "),
        ("lost canvas", " shounen fantasia batalha "),
        ("saint seiya", " shounen fantasia batalha "),
        ("nanatsu", " shounen fantasia comedia "),
        ("seven deadly sins", " shounen fantasia comedia "),
        ("attack on titan", " shounen acao aventura militar guerra drama "),
        ("shingeki", " shounen acao aventura militar guerra drama "),
        ("my hero", " shounen acao poderes "),
        ("bnha", " shounen acao poderes "),
        ("pokemon", " shounen aventura kids "),
        ("pokémon", " shounen aventura kids "),
        // shoujo / romance
        ("sailor moon", " shojo romance magical girl "),
        ("cardcaptor", " shojo romance magical girl "),
        ("your name", " shojo romance fantasia sobrenatural "),
        ("kiminano", " shojo romance fantasia sobrenatural "),
        ("a silent voice", " shojo drama escolar "),
        ("koe no katachi", " shojo drama escolar "),
        // seinen / maduro
        ("tokyo ghoul", " seinen horror terror sangue psicologico misterio "),
        ("chainsaw", " seinen horror terror sangue gore escuro "),
        ("death note", " seinen misterio psicologico sobrenatural investigacao policial "),
        ("berserk", " seinen fantasia escuro gore sangue "),
        ("frieren", " seinen fantasia magia "),
        ("dandadan", " seinen comedia sobrenatural misterio "),
        ("dan da dan", " seinen comedia sobrenatural misterio "),
        ("prison school", " seinen comedia escolar ecchi "),
        ("evangelion", " seinen mecha robo guerra psicologico "),
        ("neon genesis", " seinen mecha robo guerra psicologico "),
        ("solo leveling", " seinen acao fantasia "),
        // demografia kids
        ("ben 10", " kodomo kids ficcao "),
        // mecha / ficção
        ("edens zero", " mecha ficcao sci-fi comedia "),
        ("aldnoah", " mecha militar ficcao "),
        ("cowboy bebop", " ficcao espaco jazz "),
        ("re: creators", " ficcao virtual drama "),
        ("star wars visions", " ficcao antologia "),
        ("cyberpunk", " ficcao tecnologia acao "),
        ("fool night", " ficcao drama misterio "),
        // temas MAL
        ("yu-gi-oh", " game duel fantasia acao "),
        ("yugioh", " game duel fantasia acao "),
        ("yu gi oh", " game duel fantasia acao "),
        ("vrains", " game duel esportes "),
        ("king of fighters", " esporte luta competicao "),
        ("blue lock", " esporte futebol competicao atleta "),
        ("haikyuu", " esporte voleibol competicao atleta "),
        ("new game", " comedia slice of life "),
        ("spy x family", " comedia slice of life escolar "),
        ("one punch", " comedia parodia poderes "),
        ("mob psycho", " comedia psicologico "),
        ("dorohedoro", " comedia horror misterio "),
        ("tower of god", " fantasia hunter "),
        ("oshi no ko", " drama entretenimento "),
        ("vinland", " historico guerra drama "),
        ("vinlândia", " historico guerra drama "),
        ("dororo", " historico acao escuro "),
        ("touken ranbu", " historico acao "),
        ("hanamaru", " historico acao "),
        ("junji ito", " horror misterio antologia sobrenatural "),
        ("ghibli", " fantasia familia aventura "),
        ("totoro", " kids slice of life familia "),
        ("spirited away", " fantasia aventura "),
    ];
    H.iter().find(|(k, _)| t.contains(k)).map(|(_, h)| *h)
}

fn normalize_genre(s: &str) -> String {
    genre::normalize_genre(s)
}

fn push_unique(out: &mut Vec<String>, key: String) {
    if !key.is_empty() && !out.contains(&key) {
        out.push(key);
    }
}

/// Gêneros principais vindos apenas das tags do site (canonicalizados).
fn site_main_genres(m: &Movie) -> Vec<String> {
    let mut out = Vec::new();
    for raw in &m.genres {
        for key in genre::canonical_genres(raw) {
            push_unique(&mut out, key);
        }
    }
    out
}

/// Gêneros principais efetivos: tags do site + gêneros oficiais do TMDB
/// (cache) + gêneros MAL (anime). É a MESMA fonte usada pelos buckets da
/// Home, pela página de gênero, pelos filtros e pelas badges.
fn effective_genres(m: &Movie) -> Vec<String> {
    let mut out = Vec::new();
    for raw in &m.genres {
        for key in genre::canonical_genres(raw) {
            push_unique(&mut out, key);
        }
    }
    if let Some(ti) = crate::tmdb::cached(m) {
        for g in &ti.genres {
            for key in genre::canonical_genres(g) {
                push_unique(&mut out, key);
            }
        }
    }
    let anime = is_anime(m);
    if anime {
        if let Some(mi) = crate::mal::cached(m) {
            for g in &mi.genres {
                for key in genre::canonical_genres(g) {
                    push_unique(&mut out, key);
                }
            }
        }
        // animação asiática sai de "animacao" e entra em "anime"
        out.retain(|k| k != "animacao");
        push_unique(&mut out, "anime".to_string());
    }
    out
}

/// Tags que aparecem no campo gênero mas não são gênero/tema útil de
/// exibição (formato, tipo de post, ruído de software etc.).
fn is_noise_genre_tag(tag: &str) -> bool {
    const NOISE: &[&str] = &[
        "serie", "series", "seriado", "seriados", "show", "shows", "programa",
        "programas", "reality", "reality show", "reality tv", "game show",
        "talk show", "especial de tv", "programa de tv", "videos da televisao",
        "novela", "novelas", "telenovela", "minisserie", "nacional", "torrent",
        "download", "downloads", "video", "videos", "dvd", "dvd rip", "bluray",
        "bluray 1080p", "curta", "curta metragem", "short", "ost",
        "soundtrack", "trilha sonora", "score", "original score", "stand up",
        "game", "jogo", "jogos", "pc", "simulador", "simuladores", "software",
    ];
    NOISE.contains(&tag)
}

/// Gêneros para exibição em cards/badges usando só o site (barato, sem
/// tocar nos caches TMDB/MAL a cada frame). Prefere os gêneros principais
/// canônicos; só cai para tags temáticas quando não há nenhum principal.
fn site_display_genres(m: &Movie) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for key in site_main_genres(m) {
        let lab = genre_label(&key);
        if !lab.is_empty() && seen.insert(norm(&lab)) {
            out.push(lab);
        }
    }
    if !out.is_empty() {
        return out;
    }
    for raw in &m.genres {
        for tag in genre::classify_genre(raw) {
            if is_noise_genre_tag(&tag) {
                continue;
            }
            let lab = genre_label(&tag);
            if !lab.is_empty() && seen.insert(norm(&lab)) {
                out.push(lab);
            }
        }
    }
    out
}

/// Gêneros para exibição (badges/detalhe): efetivos (site + TMDB/MAL),
/// com fallback para tags temáticas quando não há gênero principal.
fn display_genres(m: &Movie) -> Vec<String> {
    let keys = effective_genres(m);
    if keys.is_empty() {
        return site_display_genres(m);
    }
    keys.iter().map(|k| genre_label(k)).collect()
}

/// cor de destaque do título = média das cores dos gêneros principais
/// (mistura o fg de até 3 gêneros — cada filme/série ganha sua cor)
fn movie_accent(m: &Movie) -> egui::Color32 {
    let keys = effective_genres(m);
    let mut r = 0u32;
    let mut g = 0u32;
    let mut b = 0u32;
    let mut n = 0u32;
    for key in keys.iter().take(3) {
        let (_, fg) = genre_style(key);
        r += fg.r() as u32;
        g += fg.g() as u32;
        b += fg.b() as u32;
        n += 1;
    }
    if n == 0 {
        return egui::Color32::WHITE;
    }
    egui::Color32::from_rgb((r / n) as u8, (g / n) as u8, (b / n) as u8)
}

/// interpolação linear entre duas cores (t=0 → a, t=1 → b)
fn mix_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let l = |x: u8, y: u8| (x as f32 * (1.0 - t) + y as f32 * t) as u8;
    egui::Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

/// fundo da página de detalhe colorido pelos gêneros do título:
/// - 1-2 gêneros → gradiente LINEAR esquerda → direita
/// - 3+ gêneros → radial CONCÊNTRICO (cada gênero = um anel)
/// as cores são bem escurecidas pro texto branco ficar legível
fn paint_detail_gradient(ui: &mut egui::Ui, m: &Movie) {
    use egui::{Color32 as C, Pos2, Vec2};
    let rect = ui.max_rect();
    if rect.width() < 10.0 || rect.height() < 10.0 {
        return;
    }
    let mut cols: Vec<C> = effective_genres(m)
        .iter()
        .take(5)
        .map(|k| genre_style(k).1)
        .collect();
    if cols.is_empty() {
        cols.push(C::from_rgb(229, 9, 20));
    }
    while cols.len() < 2 {
        let c = cols[0];
        cols.push(mix_color(c, C::WHITE, 0.35));
    }
    let bg = C::from_rgb(10, 10, 16);
    // escurece cada cor de gênero: 55% em direção ao fundo + luminância
    // reduzida — colore sem brigar com a fonte branca
    let dark = |c: C| -> C {
        let d = mix_color(c, bg, 0.55);
        C::from_rgb(
            (d.r() as f32 * 0.5) as u8,
            (d.g() as f32 * 0.5) as u8,
            (d.b() as f32 * 0.5) as u8,
        )
    };
    let dcols: Vec<C> = cols.iter().map(|&c| dark(c)).collect();

    let mut mesh = egui::Mesh::default();
    let push_v = |mesh: &mut egui::Mesh, pos: Pos2, col: C| -> u32 {
        mesh.colored_vertex(pos, col);
        mesh.vertices.len() as u32 - 1
    };

    if dcols.len() <= 2 {
        // ---------- gradiente linear esquerda → direita ----------
        let left = dcols[0];
        let right = dcols[1];
        const NX: usize = 48;
        const NY: usize = 6;
        let mut prev: Vec<u32> = Vec::new();
        for iy in 0..=NY {
            let y = rect.min.y + rect.height() * iy as f32 / NY as f32;
            let mut row: Vec<u32> = Vec::with_capacity(NX + 1);
            for ix in 0..=NX {
                let x = rect.min.x + rect.width() * ix as f32 / NX as f32;
                let t = ix as f32 / NX as f32;
                let mut col = mix_color(left, right, t);
                // fade nas bordas p/ não emendar com o painel
                let dx = (x - rect.min.x).min(rect.max.x - x) / 30.0;
                let dy = (y - rect.min.y).min(rect.max.y - y) / 30.0;
                let edge = dx.min(dy).clamp(0.0, 1.0);
                col = mix_color(col, bg, (1.0 - edge) * 0.4 + 0.08);
                row.push(push_v(&mut mesh, Pos2::new(x, y), col));
            }
            if iy > 0 {
                for ix in 0..NX {
                    mesh.add_triangle(prev[ix], row[ix], row[ix + 1]);
                    mesh.add_triangle(prev[ix], row[ix + 1], prev[ix + 1]);
                }
            }
            prev = row;
        }
    } else {
        // ---------- radial concêntrico: cada gênero = um anel ----------
        let center = Pos2::new(rect.center().x, rect.min.y + rect.height() * 0.12);
        let radius = rect.width().max(rect.height()) * 1.05;
        const SEG: usize = 72;
        const RINGS: usize = 12;
        let n = dcols.len();
        // anel i (0=centro … RINGS=borda externa): banda de gênero
        // contada de fora pra dentro; vizinho misturado p/ suavizar
        let ring_col = |i: usize| -> C {
            let band = (RINGS - i) % n;
            let next = (band + 1) % n;
            let base = mix_color(dcols[band], dcols[next], 0.35);
            let inward = i as f32 / RINGS as f32; // 0 centro → 1 borda
            let mut col = mix_color(base, bg, inward * 0.15);
            if i == 0 {
                col = mix_color(col, bg, 0.55);
            }
            if i == RINGS {
                col = mix_color(col, bg, 0.85);
            }
            col
        };
        let v_center = push_v(&mut mesh, center, ring_col(0));
        let mut prev: Vec<u32> = Vec::new();
        for r_i in 1..=RINGS {
            let rad = radius * r_i as f32 / RINGS as f32;
            let col = ring_col(r_i);
            let mut ring: Vec<u32> = Vec::with_capacity(SEG);
            for j in 0..SEG {
                let ang = std::f32::consts::TAU * j as f32 / SEG as f32;
                let pos = center + Vec2::new(ang.cos() * rad, ang.sin() * rad);
                ring.push(push_v(&mut mesh, pos, col));
            }
            if r_i == 1 {
                for j in 0..SEG {
                    let j1 = (j + 1) % SEG;
                    mesh.add_triangle(v_center, ring[j], ring[j1]);
                }
            } else {
                for j in 0..SEG {
                    let j1 = (j + 1) % SEG;
                    mesh.add_triangle(prev[j], ring[j], ring[j1]);
                    mesh.add_triangle(prev[j], ring[j1], prev[j1]);
                }
            }
            prev = ring;
        }
    }
    ui.painter().add(egui::Shape::mesh(mesh));
}

/// glow radial suave (elíptico): centro na cor/alpha, borda transparente.
/// Uso em halos de luz, partículas grandes e iluminação de destaque.
fn paint_radial_glow(
    p: &egui::Painter,
    center: egui::Pos2,
    rx: f32,
    ry: f32,
    color: egui::Color32,
    alpha: u8,
) {
    if alpha == 0 || rx <= 0.0 || ry <= 0.0 {
        return;
    }
    const N: usize = 32;
    let mut mesh = egui::Mesh::default();
    let center_col =
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha);
    let edge = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 0);
    mesh.colored_vertex(center, center_col);
    for i in 0..=N {
        let a = i as f32 / N as f32 * std::f32::consts::TAU;
        mesh.colored_vertex(
            center + egui::vec2(a.cos() * rx, a.sin() * ry),
            edge,
        );
    }
    for i in 0..N {
        mesh.add_triangle(0, (i + 1) as u32, (i + 2) as u32);
    }
    p.add(egui::Shape::mesh(mesh));
}

/// gradiente vertical linear entre `top` e `bottom` num retângulo.
fn paint_vertical_gradient(
    p: &egui::Painter,
    rect: egui::Rect,
    top: egui::Color32,
    bottom: egui::Color32,
) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 3);
    mesh.add_triangle(0, 3, 2);
    p.add(egui::Shape::mesh(mesh));
}

/// FX de projetor do splash: cones de luz saindo dos cantos superiores
/// convergindo pro centro, uma faixa clara varrendo a tela e poeira
/// flutuando nos feixes. `elapsed` anima; `fade` é o alpha global.
fn paint_projector_fx(ui: &mut egui::Ui, elapsed: f32, fade: f32) {
    use egui::{Color32 as C, Pos2};
    fn vtx(mesh: &mut egui::Mesh, pos: Pos2, col: C) -> u32 {
        mesh.colored_vertex(pos, col);
        mesh.vertices.len() as u32 - 1
    }
    let rect = ui.ctx().screen_rect();
    if rect.width() < 10.0 || fade <= 0.0 {
        return;
    }
    let t = elapsed;
    let warm = |a: f32| -> C {
        C::from_rgba_unmultiplied(
            255,
            236,
            200,
            (a.clamp(0.0, 1.0) * fade * 255.0) as u8,
        )
    };

    // ---------- 1) cones de luz dos cantos superiores ----------
    // sway lento do apex + base oscilando — feixe "respira"
    for side in [0.0f32, 1.0] {
        let left = side == 0.0;
        let sway = (t * 0.45 + side * 2.4).sin() * 0.022; // fração da largura
        let apex_x = rect.min.x
            + rect.width() * (if left { 0.05 } else { 0.95 })
            + sway * rect.width();
        let apex = Pos2::new(apex_x, rect.min.y - 12.0);
        // halo quente no bocal do projetor (pulsa de leve)
        let halo = 0.55 + 0.45 * (t * 1.4 + side * 1.7).sin().abs();
        paint_radial_glow(
            ui.painter(),
            Pos2::new(apex_x, rect.min.y),
            rect.width() * 0.15,
            rect.height() * 0.20,
            C::from_rgb(255, 232, 190),
            (44.0 * halo * fade) as u8,
        );
        let base_y = rect.min.y + rect.height() * 0.70;
        // base do feixe: segmento largo deslocado pro lado oposto —
        // os dois cones se cruzam no centro (estilo projetor duplo)
        let (fx0, fx1) = if left { (0.10, 0.72) } else { (0.28, 0.90) };
        let s = sway * 1.6;
        for (spread, apex_a, base_a) in
            [(1.0f32, 0.20f32, 0.0f32), (1.55, 0.085, 0.0)]
        {
            let x0 = rect.min.x + rect.width() * (fx0 + s) - rect.width() * 0.06 * (spread - 1.0);
            let x1 = rect.min.x + rect.width() * (fx1 + s) + rect.width() * 0.06 * (spread - 1.0);
            let mut mesh = egui::Mesh::default();
            let a = vtx(&mut mesh, apex, warm(apex_a));
            let b = vtx(&mut mesh, Pos2::new(x0, base_y), warm(base_a));
            let c = vtx(&mut mesh, Pos2::new(x1, base_y), warm(base_a));
            mesh.add_triangle(a, b, c);
            ui.painter().add(egui::Shape::mesh(mesh));
        }
    }

    // ---------- 2) faixa de luz varrendo esquerda → direita ----------
    // passa a cada ~3.5s como um "flash" do projetor
    let band_w = rect.width() * 0.24;
    let travel = rect.width() + band_w * 2.0;
    let period = 3.5f32;
    let bx = rect.min.x - band_w + (t * travel / period) % travel;
    {
        const NB: usize = 20;
        let mut mesh = egui::Mesh::default();
        let mut prev: Vec<u32> = Vec::new();
        for iy in 0..=2 {
            let y = rect.min.y + rect.height() * iy as f32 / 2.0;
            let mut row: Vec<u32> = Vec::with_capacity(NB + 1);
            for ix in 0..=NB {
                let x = bx + band_w * ix as f32 / NB as f32;
                let u = ix as f32 / NB as f32;
                // perfil senoidal: 0 nas bordas → pico no centro da faixa
                let a = (u * std::f32::consts::PI).sin() * 0.11;
                row.push(vtx(&mut mesh, Pos2::new(x, y), warm(a)));
            }
            if iy > 0 {
                for ix in 0..NB {
                    mesh.add_triangle(prev[ix], row[ix], row[ix + 1]);
                    mesh.add_triangle(prev[ix], row[ix + 1], prev[ix + 1]);
                }
            }
            prev = row;
        }
        ui.painter().add(egui::Shape::mesh(mesh));
    }

    // ---------- 3) poeira flutuando nos feixes ----------
    let painter = ui.painter().clone();
    for i in 0..46u32 {
        let h = |k: u32| -> f32 {
            let x = (i.wrapping_mul(2654435761) ^ k.wrapping_mul(2246822519)) >> 8;
            (x % 1000) as f32 / 1000.0
        };
        let px = 0.18 + h(1) * 0.64;
        let speed = 5.0 + h(3) * 13.0;
        let drift = (t * (3.0 + h(2) * 7.0)).sin() * 16.0;
        let x = rect.min.x + rect.width() * px + drift;
        let y = rect.min.y
            + ((h(2) * rect.height() + t * speed) % rect.height().max(1.0));
        let tw = (t * 0.6 + h(1) * std::f32::consts::TAU).sin() * 0.5 + 0.5;
        if i % 7 == 0 {
            // bokeh morno flutuando no feixe
            let r = 6.0 + h(3) * 9.0;
            let a = ((0.05 + tw * 0.08) * fade * 255.0) as u8;
            paint_radial_glow(
                &painter,
                Pos2::new(x, y),
                r * 1.5,
                r * 1.5,
                C::from_rgb(255, 230, 190),
                a,
            );
        } else {
            let a = 0.06 + tw * 0.13;
            let r = 0.9 + h(3) * 2.0;
            painter.circle_filled(Pos2::new(x, y), r, warm(a));
        }
    }
}

/// faixa de luz em onda: ribbon horizontal ondulante com alpha suave
/// nas bordas — base dos efeitos de luz ambientes das páginas.
/// `vel` oscila com o tempo → a onda muda de direção devagar, como
/// deriva orgânica ("transitando de direções aleatórias").
#[allow(clippy::too_many_arguments)]
fn paint_light_wave(
    painter: &egui::Painter,
    rect: egui::Rect,
    color: egui::Color32,
    base_y: f32,
    amp: f32,
    thick: f32,
    k: f32,
    speed: f32,
    phase: f32,
    t: f32,
) {
    use egui::Pos2;
    const NX: usize = 30;
    const NR: usize = 3; // topo / centro / base (gradiente de alpha)
    // velocidade efetiva vai de -speed a +speed num ciclo longo —
    // a faixa desliza pra um lado, para e volta pro outro suavemente
    let vel = speed * (t * 0.06 + phase * 1.9).sin();
    let mut mesh = egui::Mesh::default();
    for ix in 0..=NX {
        let u = ix as f32 / NX as f32;
        let x = rect.min.x + rect.width() * u;
        // soma de 2 senos com direções opostas → ondulação orgânica
        let w1 = (u * k + t * vel + phase).sin();
        let w2 = (u * k * 2.63 - t * vel * 0.55 + phase * 1.71).cos();
        let cy = rect.min.y + rect.height() * (base_y + amp * (0.62 * w1 + 0.38 * w2));
        let th = rect.height() * thick * (0.72 + 0.28 * w1);
        for r in 0..NR {
            let v = r as f32 / (NR - 1) as f32;
            let a = if r == 1 { color.a() } else { 0 };
            mesh.colored_vertex(
                Pos2::new(x, cy - th * 0.5 + th * v),
                egui::Color32::from_rgba_unmultiplied(
                    color.r(),
                    color.g(),
                    color.b(),
                    a,
                ),
            );
        }
    }
    for ix in 0..NX {
        for r in 0..NR - 1 {
            let i0 = (ix * NR + r) as u32;
            let i1 = (ix * NR + r + 1) as u32;
            let j0 = ((ix + 1) * NR + r) as u32;
            let j1 = ((ix + 1) * NR + r + 1) as u32;
            mesh.add_triangle(i0, i1, j1);
            mesh.add_triangle(i0, j1, j0);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// luzes ambientes escuras sobre o fundo da página — faixas de onda
/// coloridas que derivam e mudam de direção suavemente + motas de
/// poeira nas mesmas cores. `colors` já deve vir escurecido.
fn paint_ambient_fx(
    ui: &mut egui::Ui,
    colors: &[egui::Color32],
    elapsed: f32,
) {
    use egui::{Color32 as C, Pos2};
    let rect = ui.clip_rect();
    if rect.width() < 10.0 || colors.is_empty() {
        return;
    }
    let painter = ui.painter().clone();
    let t = elapsed;
    // parâmetros por índice de cor: altura base, nº de ondas no
    // caminho, espessura, velocidade e fase — cada faixa tem
    // "personalidade" própria pra composição ficar orgânica
    const BASE_Y: [f32; 6] = [0.20, 0.38, 0.55, 0.30, 0.48, 0.68];
    const K: [f32; 6] = [5.0, 3.6, 6.5, 4.2, 7.0, 3.2];
    const AMP: [f32; 6] = [0.055, 0.075, 0.050, 0.065, 0.045, 0.070];
    const THICK: [f32; 6] = [0.15, 0.19, 0.13, 0.17, 0.12, 0.18];
    const SPD: [f32; 6] = [0.50, -0.38, 0.44, -0.30, 0.36, -0.52];
    for (i, c) in colors.iter().enumerate() {
        let n = i % 6;
        let col = C::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 108);
        // halo suave atrás de cada faixa — iluminação volumétrica
        let cy = rect.min.y
            + rect.height() * (BASE_Y[n] + AMP[n] * (t * 0.18 + i as f32 * 1.37).sin());
        paint_radial_glow(
            &painter,
            Pos2::new(rect.center().x, cy),
            rect.width() * 0.42 * THICK[n] * 4.2,
            rect.height() * AMP[n] * 3.4,
            *c,
            34,
        );
        paint_light_wave(
            &painter,
            rect,
            col,
            BASE_Y[n],
            AMP[n],
            THICK[n],
            K[n],
            SPD[n],
            i as f32 * 1.37,
            t,
        );
    }
    // motas de poeira subindo devagar, tingidas pelas cores do tema
    // + bokeh/partículas luminosas maiores para dar profundidade
    for i in 0..46u32 {
        let h = |k: u32| -> f32 {
            let x = (i.wrapping_mul(2654435761) ^ k.wrapping_mul(2246822519)) >> 8;
            (x % 1000) as f32 / 1000.0
        };
        let ci = (i as usize) % colors.len();
        let c = colors[ci];
        let speed = 6.0 + h(3) * 14.0;
        let sway = (t * (0.4 + h(2) * 0.5) + h(1) * std::f32::consts::TAU).sin() * 22.0;
        let x = rect.min.x + rect.width() * (0.08 + h(1) * 0.84) + sway;
        let y = rect.min.y
            + rect.height()
            - ((h(2) * rect.height() + t * speed) % rect.height().max(1.0));
        let tw = (t * 0.5 + h(1) * std::f32::consts::TAU).sin() * 0.5 + 0.5;
        if i % 6 == 0 {
            // bokeh luminoso com brilho pulsante
            let base = mix_color(c, C::WHITE, 0.35);
            let r = 7.0 + h(3) * 10.0;
            paint_radial_glow(
                &painter,
                Pos2::new(x, y),
                r * 1.6,
                r * 1.6,
                base,
                (18.0 + tw * 34.0) as u8,
            );
        } else {
            // núcleo pequeno + halo discreto
            let a = (28.0 + tw * 48.0) as u8;
            let col = C::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a);
            let r = 1.1 + h(3) * 2.0;
            let base = mix_color(c, C::WHITE, 0.25);
            paint_radial_glow(
                &painter,
                Pos2::new(x, y),
                r * 3.2,
                r * 3.2,
                base,
                (a as f32 * 0.35) as u8,
            );
            painter.circle_filled(Pos2::new(x, y), r, col);
        }
    }
}

/// tipo de áudio de uma seção do post pelo título
/// ("DUAL ÁUDIO / DUBLADO" → Dual, ":: LEGENDADO ::" → Legendado)
fn section_audio(title: &str) -> AudioType {
    let t = title.to_lowercase();
    if t.contains("dual") {
        AudioType::Dual
    } else if t.contains("dublado") {
        AudioType::Dublado
    } else if t.contains("legendado") {
        AudioType::Legendado
    } else {
        AudioType::Desconhecido
    }
}

/// extrai a parte de áudio do rótulo de um magnet
/// ("Episódio 01 • Legendado • 720p" → "Legendado")
fn magnet_audio(label: &str) -> Option<String> {
    label
        .split(" • ")
        .map(|p| p.trim())
        .find(|p| matches!(*p, "Dublado" | "Dual" | "Legendado"))
        .map(|p| p.to_string())
}

/// remove palavras de áudio soltas do texto ("Dublado 1080p" → "1080p")
/// — o tipo de áudio entra como parte própria do botão, não duplicar
fn strip_audio_words(s: &str) -> String {
    s.split_whitespace()
        .filter(|w| {
            !matches!(
                w.to_lowercase().as_str(),
                "dublado" | "legendado" | "dual" | "dub" | "audio" | "áudio"
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// "Dublado Oficial" / "Dublado Não Oficial" / "Dublado" — a
/// oficialidade só se aplica a dublado; Dual/Legendado passam direto
fn audio_tag(v: &Movie, base: &str) -> String {
    if base.to_lowercase().starts_with("dublado") {
        if v.official_dub {
            return "Dublado Oficial".to_string();
        }
        let t = v.title.to_lowercase();
        if t.contains("não oficial") || t.contains("nao oficial") {
            return "Dublado Não Oficial".to_string();
        }
    }
    base.to_string()
}

/// extrai (episódio inicial, episódio final?) de um rótulo —
/// "Episódio 05" → (5,None); "Episódio 01 ao 07" → (1,Some(7));
/// "S01E05" e "1x05" → (5,None)
fn episode_nums(label: &str) -> Option<(u32, Option<u32>)> {
    use std::sync::LazyLock;
    let t = label.to_lowercase();
    // range primeiro: "episódio 01 ao 07", "episódios 1 e 2", "ep 1-3"
    static RE_RANGE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?:epis[oó]dio|epis[oó]dios|episode|episodes|ep\.?|cap[ií]tulo|cap\.?)\s*(\d+)\s*(?:ao|até|a|e|-)\s*(\d+)",
        )
        .unwrap()
    });
    if let Some(c) = RE_RANGE.captures(&t) {
        let a: u32 = c[1].parse().ok()?;
        let b: u32 = c[2].parse().ok()?;
        return Some((a, (b > a).then_some(b)));
    }
    // compacto: S01E05 / s1e5 / 1x05
    static RE_SXXEXX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:s(\d{1,2})e|(\d{1,2})x)(\d{1,3})").unwrap()
    });
    if let Some(c) = RE_SXXEXX.captures(&t) {
        let ep: u32 = c[3].parse().ok()?;
        return Some((ep, None));
    }
    // por extenso: "episódio 05", "episode 3", "ep. 12", "cap. 3"
    static RE_WORD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?:epis[oó]dio|epis[oó]dios|episode|episodes|ep\.?|cap[ií]tulo|cap\.?)\s*(\d+)",
        )
        .unwrap()
    });
    let c = RE_WORD.captures(&t)?;
    let ep: u32 = c[1].parse().ok()?;
    Some((ep, None))
}

/// rótulo de episódio abreviado: "Episódio 05" + temporada 2 → "E05S02";
/// range "Episódio 01 ao 07" → "E01-07S02"; sem temporada → "E05".
/// Rótulo sem número de episódio volta como texto puro.
fn ep_tag(label: &str, season: Option<u8>) -> Option<String> {
    if let Some((a, b)) = episode_nums(label) {
        let sn = season.filter(|&s| s != u8::MAX);
        return Some(match (b, sn) {
            (Some(e2), Some(s)) => format!("E{a:02}-E{e2:02}S{s:02}"),
            (Some(e2), None) => format!("E{a:02}-E{e2:02}"),
            (None, Some(s)) => format!("E{a:02}S{s:02}"),
            (None, None) => format!("E{a:02}"),
        });
    }
    let t = label.trim().trim_end_matches(':').trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn lite_movie_matches(
    m: &MovieLite,
    f: &Filters,
    favs: &HashMap<u64, Movie>,
    genre_ids: Option<&HashSet<u64>>,
) -> bool {
    if f.favorites_only && !favs.contains_key(&m.id) {
        return false;
    }
    match f.media_type {
        1 if m.is_series => return false,
        2 if !m.is_series => return false,
        _ => {}
    }
    if !f.genres.is_empty() {
        // Alinhado aos buckets efetivos (site + TMDB + MAL + anime):
        // `genre_ids` é a união dos ids dos buckets dos gêneros pedidos.
        // Fallback (sem índice): canonicaliza as tags do cache lite.
        match genre_ids {
            Some(ids) => {
                if !ids.contains(&m.id) {
                    return false;
                }
            }
            None => {
                let mut mg: HashSet<String> = HashSet::new();
                for g in &m.genres {
                    for k in genre::canonical_genres(g) {
                        mg.insert(k);
                    }
                }
                if !f
                    .genres
                    .iter()
                    .any(|g| mg.contains(&normalize_genre(g)))
                {
                    return false;
                }
            }
        }
    }
    if let Some(min) = f.year_min {
        if m.year.map_or(true, |y| y < min) {
            return false;
        }
    }
    if let Some(max) = f.year_max {
        if m.year.map_or(true, |y| y > max) {
            return false;
        }
    }
    if f.imdb_min > 0.0 {
        match m.imdb {
            Some(r) if r >= f.imdb_min => {}
            _ => return false,
        }
    }
    if !f.qualities.is_empty() {
        let mq: HashSet<String> = m.qualities.iter().map(|q| norm(q)).collect();
        if !f.qualities.iter().any(|q| mq.contains(&norm(q))) {
            return false;
        }
    }
    if !f.audio.is_empty() && !f.audio.contains(&m.audio) {
        return false;
    }
    if !f.search.is_empty() {
        // busca por termos: TODOS os termos devem aparecer (em qualquer ordem)
        // em título, título original, link, gêneros e sinopse — ex:
        // "ultima coisa mary" encontra "A Última Coisa que Mary Viu";
        // "zumbi" encontra qualquer título cuja sinopse cite zumbis
        let genres_hay = m
            .genres
            .iter()
            .map(|g| {
                let mut parts = genre::classify_genre(g);
                let cleaned = genre::clean_genre(g);
                if !cleaned.is_empty() {
                    parts.push(cleaned);
                }
                parts.join(" ")
            })
            .collect::<Vec<_>>()
            .join(" ");
        let hay = format!(
            "{} {} {} {} {}",
            norm(&m.title),
            m.title_orig.as_deref().map(norm).unwrap_or_default(),
            norm(&m.link),
            genres_hay,
            m.search_text
        );
        let terms: Vec<String> = norm(&f.search)
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();
        if terms.is_empty() {
            return false;
        }
        // fallback "achatado": ignora espaços/hífens/apóstrofos —
        // "yugioh" acha "Yu-Gi-Oh!", "starwars" acha "Star Wars"
        let hay_sq: String = hay.chars().filter(|c| c.is_alphanumeric()).collect();
        let all_hit = terms.iter().all(|t| {
            if hay.contains(t.as_str()) {
                return true;
            }
            let tsq: String = t.chars().filter(|c| c.is_alphanumeric()).collect();
            !tsq.is_empty() && hay_sq.contains(&tsq)
        });
        if !all_hit {
            return false;
        }
    }
    true
}

fn sort_movies(v: &mut Vec<Movie>, mode: SortMode) {
    match mode {
        SortMode::Recentes => v.sort_by(|a, b| b.date.cmp(&a.date)),
        SortMode::Nota => v.sort_by(|a, b| {
            b.imdb
                .partial_cmp(&a.imdb)
                .unwrap_or(std::cmp::Ordering::Equal)
        }),
        SortMode::Ano => v.sort_by(|a, b| b.year.cmp(&a.year).then(b.date.cmp(&a.date))),
        SortMode::Titulo => v.sort_by(|a, b| norm(&a.title).cmp(&norm(&b.title))),
    }
}

// ---------------- app ----------------

#[derive(Clone)]
enum Page {
    Home,
    Explore,
    Favorites,
    Downloads,
    Downloaded,
    Detail(Movie),
    /// página de um gênero principal → fileiras de sub-gêneros
    Genre(String),
}

/// tipo de transição animada entre páginas
#[derive(Clone, Copy, PartialEq)]
enum AnimMode {
    /// troca de aba: slide + fade
    Tab,
    /// card → detalhe: "zoom" revelando a partir do ponto clicado
    Push,
    /// voltar do detalhe: slide + fade (mais rápido)
    Pop,
}

/// resultado da última sincronização do catálogo — exibido por alguns
/// segundos no feedback flutuante de progresso
#[derive(Clone)]
struct SyncSummary {
    at: Instant,
    pages: u32,
    total: u32,
    failed: u32,
    new_titles: u32,
    truncated: bool,
    error: Option<String>,
}

pub struct LauncherApp {
    api: Arc<Api>,
    tm: TorrentManager,
    page: Page,

    filters: Filters,
    pending_filters: Filters,
    /// cache leve para filtros (~200 filmes por bloco)
    lite_catalog: Vec<MovieLite>,
    lite_index: HashMap<u64, usize>,
    lite_block_num: u32,
    lite_block_fill: usize,
    /// cache completo para detalhes (sinopse, magnet, poster, etc.)
    catalog: Vec<Movie>,
    catalog_index: HashMap<u64, usize>,
    catalog_version: u64,
    catalog_key: u64,
    next_key: u64,
    bg_rx: Receiver<BgMsg>,
    bg_tx: std::sync::mpsc::Sender<BgMsg>,
    loading_pages: u32,
    loading_total: u32,
    loading_failed: u32,
    loading_new: u32,
    loading_retry: u32,
    loading_done: bool,
    fetch_running: bool,
    fetch_started: Option<Instant>,
    sync_summary: Option<SyncSummary>,
    last_sync: Option<Instant>,
    truncated: bool,

    favorites: HashMap<u64, Movie>,
    /// "Assistir depois": ids na ordem em que foram adicionados
    watchlist: Vec<u64>,
    /// títulos marcados como "já assistido"
    watched_history: HashSet<u64>,
    /// perfil do usuário pra recomendação: aberturas por título e
    /// frequência de buscas (ambos persistidos nas prefs)
    opened_counts: HashMap<u64, u32>,
    search_counts: HashMap<String, u32>,
    /// bump quando opened_counts/search_counts mudam — entra na key
    /// das fileiras da Home pra rebuildar a recomendação
    profile_rev: u64,
    /// rev do watchlist — entra na key das fileiras da Home pra
    /// rebuildar quando a fila muda
    watchlist_rev: u64,
    /// fila de downloads: 1 torrent baixando por vez — os próximos
    /// entram aqui e disparam quando o atual termina (memória apenas:
    /// não sobrevive a restart)
    dl_queue: VecDeque<QueuedDl>,
    prefs_dirty: bool,
    last_save: Instant,

    downloads: Vec<DownloadInfo>,
    downloaded: Vec<DownloadedRec>,
    download_dir_input: String,
    dl_limit_input: String,
    ul_limit_input: String,
    /// campo pra colar magnet/torrent manual na página de downloads
    magnet_input: String,
    /// painéis de seleção de episódios abertos (por id do download)
    ep_open: HashSet<u32>,
    /// arquivos marcados para download por torrent (vazio = todos)
    ep_sel: HashMap<u32, HashSet<usize>>,

    toast: Option<(String, Instant)>,

    order_cache_key: String,
    visible_cache: Vec<usize>,
    home_cache: Vec<usize>,
    pending_delete_confirm: Option<DownloadedRec>,

    // transição animada entre páginas
    anim_t: f32,
    anim_mode: AnimMode,
    anim_origin: Option<egui::Rect>,
    hero_dt: f32,
    fan_pos: f32,
    fan_goal: f32,
    fan_drag_acc: f32,
    fan_pos_at_start: f32,
    fan_dragging: bool,

    // autocomplete da busca global (cache por query digitada)
    ac_key: String,
    ac_results: Vec<usize>,
    ac_norms: Vec<String>, // título+original normalizados, paralelo a lite_catalog

    // Home em linhas por gênero + recomendação por buscas recentes
    recent_searches: Vec<String>,
    // (cur, dst) — offset contínuo em cards por linha: `cur` persegue
    // `dst` com easing → as setas deslizam os cards suavemente
    row_scroll: HashMap<String, (f32, f32)>,
    // memória do scroll das fileiras p/ resize horizontal: cards
    // mudam de tamanho → altura do conteúdo muda → offset em px
    // pularia a vista. (largura, altura conteúdo, offset, altura
    // viewport) do frame anterior + correção a aplicar no próximo
    rows_scroll_mem: Option<(f32, f32, f32, f32)>,
    rows_scroll_fix: Option<f32>,
    home_rows_key: String,
    home_rows: Vec<HomeRow>,
    home_rows_at: Instant,
    // buckets de gênero + fileiras da página de gênero (sub-gêneros)
    genre_buckets: HashMap<String, Vec<usize>>,
    buckets_key: String,
    buckets_at: Instant,
    genre_rows_key: String,
    genre_rows: Vec<HomeRow>,
    genre_rows_at: Instant,
    /// quantas fileiras já foram renderizadas — a página de gênero
    /// desenha em blocos de ~4 e o sentinela expande ao rolar,
    /// em vez de renderizar tudo de uma vez (congelava a UI)
    genre_rows_shown: usize,
    /// mesmo esquema de blocos pra Home (fileiras 'h*')
    home_rows_shown: usize,
    /// chip de filtro rápido da Home: 0=todos, 1=2020+, 2=nota>=8
    home_chip: u8,
    /// scoring das fileiras roda em thread — (key, gênero, cand)
    genre_rows_pending: Option<(String, String, Vec<usize>)>,
    genre_rows_rx: Option<std::sync::mpsc::Receiver<(String, Vec<HomeRow>)>>,
    genre_rows_loading: bool,
    /// rect do último card por fileira — o botão "Ver todos" é pintado
    /// ANTES dos cards (com o rect do frame anterior) pra o zoom do
    /// hover do card ficar numa camada acima do botão
    vt_rects: HashMap<String, egui::Rect>,
    /// "Mais como este" na página de detalhe: id do filme →
    /// (len do catálogo, índices dos títulos parecidos). O scan de
    /// ~30k títulos roda 1x por filme — não a cada frame
    similar_cache: HashMap<u64, (usize, Vec<usize>)>,
    media_tab: u8, // 1 = Filmes, 2 = Séries
    // TMDB: rev compartilhada com a thread de pré-aquecimento + gêneros já aquecidos
    tmdb_rev: Arc<std::sync::atomic::AtomicU64>,
    tmdb_warm: HashSet<String>,
    /// cache de series_key (regex) — calculado 1x por título
    sk_cache: std::cell::RefCell<HashMap<String, (String, Option<u8>)>>,
    /// splash de abertura: logo por ~5s antes da UI principal
    splash_start: Instant,
    splash_tex: Option<egui::TextureHandle>,
    /// loader de imagens — warm() enfileira pôsteres em background
    img_loader: Arc<crate::image_cache::CachedHttpLoader>,
    /// warm de pôsteres já disparado (1x por sessão)
    poster_warm: bool,
    /// filmes cujo elenco já foi pedido ao TMDB (1x por sessão)
    cast_asked: HashSet<u64>,
}

/// Resolve a URL efetiva do pôster de um título:
/// 1. pôster do site/catálogo (normalizado) se ainda não falhou;
/// 2. pôster oficial do TMDB já presente no cache;
/// 3. sem nada pronto, dispara a busca TMDB em background (uma vez).
/// Independente do `LauncherApp` para poder ser usado em funções de
/// desenho estáticas (`draw_card`, `draw_grid`).
#[derive(Clone)]
struct PosterResolver {
    loader: Arc<crate::image_cache::CachedHttpLoader>,
    ctx: egui::Context,
}

impl PosterResolver {
    fn new(
        loader: Arc<crate::image_cache::CachedHttpLoader>,
        ctx: &egui::Context,
    ) -> Self {
        Self {
            loader,
            ctx: ctx.clone(),
        }
    }

    fn resolve(&self, m: &Movie) -> Option<String> {
        if let Some(p) = m.poster.as_deref().and_then(crate::poster::normalize) {
            if !self.loader.failed(&p) {
                // uploads antigos do site costumam dar 404; já adianta a
                // busca do pôster oficial no TMDB enquanto o site tenta
                if crate::poster::is_suspect(&p)
                    && crate::tmdb::cached_poster_url(m).is_none()
                {
                    crate::tmdb::ensure_poster_async(m, &self.ctx);
                }
                return Some(p);
            }
        }
        match crate::tmdb::cached_poster_url(m) {
            Some(Some(url)) => {
                if self.loader.failed(&url) {
                    None
                } else {
                    Some(url)
                }
            }
            Some(None) => None,
            None => {
                crate::tmdb::ensure_poster_async(m, &self.ctx);
                None
            }
        }
    }
}

/// download aguardando na fila (dispara quando o ativo termina)
#[derive(Clone)]
struct QueuedDl {
    magnet: String,
    name: String,
    poster: Option<String>,
    paused: bool,
}

/// Uma fileira horizontal: rótulo + chave de gênero + índices do catálogo
#[derive(Clone)]
struct HomeRow {
    label: String,
    /// chave normalizada do gênero ("" = sem "ver todos", ex: Para você)
    key: String,
    items: Vec<usize>,
    /// 1º item vira banner largo no topo da fileira ("Para você")
    hero: bool,
}

impl LauncherApp {
    fn poster_resolver(&self, ctx: &egui::Context) -> PosterResolver {
        PosterResolver::new(self.img_loader.clone(), ctx)
    }

    pub fn new(
        api: Arc<Api>,
        tm: TorrentManager,
        img_loader: Arc<crate::image_cache::CachedHttpLoader>,
    ) -> Self {
        let prefs = load_prefs();
        let download_dir_input = prefs
            .download_dir
            .clone()
            .unwrap_or_else(|| {
                tm.download_dir
                    .read()
                    .map(|g| g.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let (bg_tx, bg_rx) = std::sync::mpsc::channel();
        let (mut lite_catalog, lite_index) = load_lite_cache();
        let (catalog, catalog_index) = load_catalog_jsonl();
        // hidrata search_text dos itens lite antigos (cache pré-campo)
        // a partir do catálogo completo em disco
        {
            let syn: HashMap<u64, String> = catalog
                .iter()
                .filter_map(|m| {
                    m.synopsis
                        .as_ref()
                        .map(|s| (m.id, norm(s).chars().take(500).collect::<String>()))
                })
                .collect();
            if !syn.is_empty() {
                for l in lite_catalog.iter_mut() {
                    if l.search_text.is_empty() {
                        if let Some(s) = syn.get(&l.id) {
                            l.search_text = s.clone();
                        }
                    }
                }
            }
        }
        let (lite_block_num, lite_block_fill) = lite_block_state();
        // Filtros default: nenhum filtro aplicado ao abrir o app
        let default_filters = Filters::default();
        let mut app = Self {
            api,
            tm,
            page: Page::Home,
            filters: default_filters.clone(),
            pending_filters: default_filters,
            lite_catalog,
            lite_index,
            lite_block_num,
            lite_block_fill,
            catalog,
            catalog_index,
            catalog_version: 0,
            catalog_key: u64::MAX,
            next_key: 1,
            bg_rx,
            bg_tx,
            loading_pages: 0,
            loading_total: 0,
            loading_failed: 0,
            loading_new: 0,
            loading_retry: 0,
            loading_done: true,
            fetch_running: false,
            fetch_started: None,
            sync_summary: None,
            last_sync: None,
            truncated: false,
            favorites: prefs.favorites,
            watchlist: prefs.watchlist,
            watched_history: prefs.watched_history,
            opened_counts: prefs.opened_counts,
            search_counts: prefs.search_counts,
            profile_rev: 0,
            watchlist_rev: 0,
            dl_queue: VecDeque::new(),
            prefs_dirty: false,
            last_save: Instant::now(),
            downloads: Vec::new(),
            downloaded: prefs.downloaded,
            download_dir_input,
            dl_limit_input: String::new(),
            ul_limit_input: String::new(),
            magnet_input: String::new(),
            ep_open: HashSet::new(),
            ep_sel: HashMap::new(),
            toast: None,
            order_cache_key: String::new(),
            visible_cache: Vec::new(),
            home_cache: Vec::new(),
            pending_delete_confirm: None,
            anim_t: 1.0,
            anim_mode: AnimMode::Tab,
            anim_origin: None,
            hero_dt: 0.0,
            fan_pos: 0.0,
            fan_goal: 0.0,
            fan_drag_acc: 0.0,
            fan_pos_at_start: 0.0,
            fan_dragging: false,
            ac_key: String::new(),
            ac_results: Vec::new(),
            ac_norms: Vec::new(),
            recent_searches: prefs.recent_searches.clone(),
            row_scroll: HashMap::new(),
            rows_scroll_mem: None,
            rows_scroll_fix: None,
            home_rows_key: String::new(),
            home_rows: Vec::new(),
            home_rows_at: Instant::now(),
            genre_buckets: HashMap::new(),
            buckets_key: String::new(),
            buckets_at: Instant::now(),
            genre_rows_key: String::new(),
            genre_rows_shown: 0,
            home_rows_shown: 0,
            home_chip: 0,
            genre_rows: Vec::new(),
            genre_rows_at: Instant::now(),
            genre_rows_pending: None,
            genre_rows_rx: None,
            genre_rows_loading: false,
            vt_rects: HashMap::new(),
            similar_cache: HashMap::new(),
            media_tab: 1,
            tmdb_rev: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            sk_cache: std::cell::RefCell::new(HashMap::new()),
            tmdb_warm: HashSet::new(),
            splash_start: Instant::now(),
            splash_tex: None,
            img_loader,
            poster_warm: false,
            cast_asked: HashSet::new(),
        };
        // Reconcilia: garante que todo filme do catálogo completo tenha
        // entrada no cache leve (para o caso de caches antigos/dessincronizados)
        let missing: Vec<MovieLite> = app
            .catalog
            .iter()
            .filter(|m| !app.lite_index.contains_key(&m.id))
            .map(movie_to_lite)
            .collect();
        for l in missing {
            app.lite_index.insert(l.id, app.lite_catalog.len());
            app.lite_catalog.push(l);
        }

        // SEM carga na abertura: o app abre instantâneo com o que já está
        // em cache. O catálogo sincroniza sob demanda (filtros/busca).
        // pasta de download salva nas prefs passa a valer pro motor torrent
        let _ = app.tm.cmd_tx.send(Cmd::SetDir(PathBuf::from(
            &app.download_dir_input,
        )));
        // migração única: caches antigos não têm `magnets`/`sections`
        // (botões por episódio replicando o post) — se a cobertura
        // estiver baixa, re-sincroniza em background até completar.
        // Quando o catálogo estiver novo, a cobertura passa de ~95%.
        let total = app.catalog.len().max(1);
        let covered = app
            .catalog
            .iter()
            .filter(|m| !m.sections.is_empty())
            .count();
        if covered * 4 < total * 3 {
            app.refresh_catalog();
        } else if !app.fetch_running {
            // compacta arquivos só quando não há fetch escrevendo neles
            std::thread::spawn(compact_catalog_files);
        }
        app
    }

    /// Sincroniza o catálogo com o site em background (todos os posts).
    /// Não bloqueia a UI — os resultados locais aparecem na hora e o
    /// catálogo vai crescendo conforme as páginas chegam.
    fn refresh_catalog(&mut self) {
        if self.fetch_running {
            return;
        }
        // NÃO limpa o catálogo: a biblioteca local já responde os filtros
        // instantaneamente; o fetch só atualiza/expande em background.
        self.fetch_running = true;
        self.fetch_started = Some(Instant::now());
        self.sync_summary = None;
        self.last_sync = Some(Instant::now());
        self.loading_done = false;
        self.truncated = false;
        self.loading_pages = 0;
        self.loading_total = 0;
        self.loading_failed = 0;
        self.loading_new = 0;
        self.loading_retry = 0;
        self.catalog_key = self.next_key;
        self.next_key += 1;
        let key = self.catalog_key;
        let tx = self.bg_tx.clone();
        spawn_fetch_full(self.api.clone(), key, tx);
    }

    /// Dispara sync automático se ainda não rodou nesta sessão ou se a
    /// última sync tem mais de 30 minutos. Chamado ao aplicar filtros.
    fn maybe_sync_catalog(&mut self) {
        let stale = self
            .last_sync
            .map(|t| t.elapsed().as_secs() > 1800)
            .unwrap_or(true);
        if stale {
            self.refresh_catalog();
        }
    }

    /// Atualiza o catálogo: analisa todos os posts do site e adiciona
    /// títulos que não existirem no catálogo atual no cache mais recente.
    /// Isso é feito sem limpar o catálogo existente — apenas expande.
    #[allow(dead_code)]
    fn atualizar_catalogo(&mut self) {
        let dir = app_base_dir();
        let api = Api::new().expect("falha ao criar API client");
        // busca todas as páginas disponíveis (per_page=100 é o limite padrão)
        let mut pagina = 1u32;
        let mut novos: Vec<Movie> = Vec::new();
        loop {
            let q = PostQuery {
                page: pagina,
                ..Default::default()
            };
            let result = api.fetch_page(&q);
            match result {
                Ok(mut posts) => {
                    for m in &posts {
                        if !self.catalog.iter().any(|c| c.id == m.id) {
                            novos.push(m.clone());
                        }
                    }
                    pagina += 1;
                    if posts.len() < 100 {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("erro ao buscar página {}: {e}", pagina);
                    break;
                }
            }
        }
        if novos.is_empty() {
            println!("já atualizado: nenhum post novo encontrado");
            return;
        }
        // normaliza posters
        for m in &mut novos {
            m.poster = m.poster.as_deref().and_then(crate::poster::normalize);
        }
        // adiciona no catálogo existente e ordena
        for m in &novos {
            self.catalog.push(m.clone());
        }
        self.catalog.sort_by(|a, b| b.date.cmp(&a.date));
        // rebuild index
        self.catalog_index.clear();
        for (i, m) in self.catalog.iter().enumerate() {
            self.catalog_index.insert(m.id, i);
        }
        // persiste nos arquivos catalog.jsonl + partições por ano
        let _ = std::fs::create_dir_all(&dir);
        // agrupa por ano para catalog_YYYY.jsonl
        let mut por_ano: HashMap<u32, Vec<Movie>> = HashMap::new();
        for m in &self.catalog {
            if let Some(ano) = m.year {
                por_ano.entry(ano.into()).or_default().push(m.clone());
            }
        }
        for (ano, filmes) in &por_ano {
            let path = dir.join(format!("catalog_{}.jsonl", ano));
            let _ = std::fs::write(&path, "");
            for m in filmes {
                if let Ok(linha) = serde_json::to_string(&m) {
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        let _ = writeln!(f, "{}", linha);
                    }
                }
            }
        }
        // escreve o catalog principal
        let path_main = dir.join("catalog.jsonl");
        let _ = std::fs::write(&path_main, "");
        for m in &self.catalog {
            if let Ok(linha) = serde_json::to_string(&m) {
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path_main)
                {
                    let _ = writeln!(f, "{}", linha);
                }
            }
        }
        println!("atualizado: {} posts novos", novos.len());
        // marca que catálogo foi atualizado
        self.last_sync = Some(Instant::now());
        self.loading_done = true;
    }

    fn drain_bg(&mut self) {
        while let Ok(msg) = self.bg_rx.try_recv() {
            match msg {
                BgMsg::Total { key, total_pages } => {
                    if key == self.catalog_key {
                        self.loading_total = total_pages;
                    }
                }
                BgMsg::Page {
                    key,
                    movies,
                    total_pages,
                } => {
                    if key == self.catalog_key {
                        // conta títulos que ainda não existiam no catálogo
                        // local antes do upsert (captação de novos conteúdos)
                        let new_count = movies
                            .iter()
                            .filter(|m| !self.catalog_index.contains_key(&m.id))
                            .count() as u32;
                        self.loading_new += new_count;
                        persist_catalog_batch(&movies);
                        for m in movies {
                            self.upsert_movie(m);
                        }
                        // conta páginas concluídas (workers chegam fora de ordem)
                        self.loading_pages += 1;
                        self.loading_total = total_pages;
                        self.loading_retry = 0;
                        self.catalog_version += 1;
                    }
                }
                BgMsg::Retrying { key, remaining } => {
                    if key == self.catalog_key {
                        self.loading_retry = remaining;
                    }
                }
                BgMsg::PageFailed { key } => {
                    if key == self.catalog_key {
                        // página que falhou de vez também conta como
                        // processada — senão a barra ficaria presa
                        self.loading_pages += 1;
                        self.loading_failed += 1;
                        self.loading_retry = 0;
                    }
                }
                BgMsg::Done {
                    key,
                    truncated,
                    error,
                } => {
                    if key == self.catalog_key {
                        self.loading_done = true;
                        self.fetch_running = false;
                        self.fetch_started = None;
                        self.truncated = truncated;
                        if error.is_some() {
                            self.loading_total = self.loading_pages.max(1);
                        } else if self.loading_failed == 0
                            && self.loading_pages > 0
                            && self.loading_pages < self.loading_total
                        {
                            // site tinha menos páginas com posts que o header
                            self.loading_total = self.loading_pages;
                        }
                        if self.loading_total == 0 {
                            self.loading_total = self.loading_pages.max(1);
                        }
                        self.loading_retry = 0;
                        self.last_sync = Some(Instant::now());
                        self.sync_summary = Some(SyncSummary {
                            at: Instant::now(),
                            pages: self.loading_pages,
                            total: self.loading_total,
                            failed: self.loading_failed,
                            new_titles: self.loading_new,
                            truncated,
                            error,
                        });
                    }
                }
            }
        }
        // downloads
        while let Ok(list) = self.tm.rx.try_recv() {
            // registra concluídos na lista persistente
            for d in &list {
                // transição baixando → semeando = acabou de concluir:
                // avisa com toast + som (só na transição — semeando
                // que já estava semeando não repete)
                if matches!(d.state, DlState::Seeding)
                    && self.downloads.iter().any(|o| {
                        o.id == d.id
                            && matches!(
                                o.state,
                                DlState::Downloading | DlState::Resolving
                            )
                    })
                {
                    self.toast = Some((
                        format!("Download concluído: {}", d.name),
                        Instant::now(),
                    ));
                    play_done_sound();
                }
                let finished = matches!(d.state, DlState::Seeding)
                    || (d.state == DlState::Paused && d.total_bytes > 0 && d.progress() >= 0.999);
                if finished && !d.output_folder.is_empty() {
                    let exists = self
                        .downloaded
                        .iter()
                        .any(|r| r.folder == d.output_folder && r.name == d.name);
                    if !exists {
                        self.downloaded.push(DownloadedRec {
                            name: d.name.clone(),
                            folder: d.output_folder.clone(),
                            size: d.total_bytes,
                            date: today_str(),
                            poster: d.poster.clone(),
                        });
                        self.prefs_dirty = true;
                    }
                }
            }
            self.downloads = list;
        }
        // fila de downloads: slot livre → dispara o próximo
        self.pump_dl_queue();
        // fileiras de gênero: resultado da thread de scoring —
        // items chegam como posições no cand, mapeia de volta pro
        // índice do catálogo
        if let Some(rx) = &self.genre_rows_rx {
            let mut last = None;
            while let Ok(m) = rx.try_recv() {
                last = Some(m);
            }
            if let Some((k, rows)) = last {
                self.genre_rows_rx = None;
                self.genre_rows_loading = false;
                if let Some((pk, _pm, pcand)) = self.genre_rows_pending.take() {
                    if pk == k {
                        self.genre_rows = rows
                            .into_iter()
                            .map(|mut r| {
                                r.items = r
                                    .items
                                    .iter()
                                    .map(|&p| pcand[p])
                                    .collect();
                                r
                            })
                            .collect();
                        self.genre_rows_key = k;
                        self.genre_rows_at = Instant::now();
                        // primeiro bloco: ~4 fileiras cobrem a tela
                        self.genre_rows_shown = 4;
                    }
                }
            }
        }
        // toast expira
        if let Some((_, t)) = &self.toast {
            if t.elapsed().as_secs() > 4 {
                self.toast = None;
            }
        }
        // salva prefs periodicamente
        if self.last_save.elapsed().as_secs() > 3 && self.prefs_dirty {
            self.save_prefs_now();
        }
    }

    fn upsert_movie(&mut self, mut m: Movie) {
        m.poster = m.poster.as_deref().and_then(crate::poster::normalize);
        let id = m.id;
        let is_new = !self.catalog_index.contains_key(&id);
        if let Some(&pos) = self.catalog_index.get(&id) {
            self.catalog[pos] = m;
        } else {
            self.catalog_index.insert(id, self.catalog.len());
            self.catalog.push(m);
        }
        // cache leve sempre reflete o filme (novo ou atualizado)
        let lite = movie_to_lite(&self.catalog[self.catalog_index[&id]]);
        if !self.lite_index.contains_key(&id) {
            self.lite_index.insert(id, self.lite_catalog.len());
            self.lite_catalog.push(lite.clone());
        } else if let Some(&pos) = self.lite_index.get(&id) {
            self.lite_catalog[pos] = lite.clone();
        }
        // persistência em lote no drain do BgMsg::Page
        // (persist_catalog_batch): 1 open por arquivo de ano em vez de
        // 1 open por filme — ~30k syscalls viram ~90 por sync
        if is_new {
            self.append_lite(&lite);
        }
    }

    /// anexa no bloco lite atual; abre bloco novo quando atinge LITE_BLOCK_SIZE
    fn append_lite(&mut self, movie: &MovieLite) {
        let dir = app_base_dir().join("lite_cache");
        let _ = std::fs::create_dir_all(&dir);
        if self.lite_block_fill >= LITE_BLOCK_SIZE {
            self.lite_block_num += 1;
            self.lite_block_fill = 0;
        }
        let path = dir.join(format!("block_{}.jsonl", self.lite_block_num));
        if let Ok(s) = serde_json::to_string(movie) {
            use std::io::Write;
            if std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| writeln!(f, "{}", s))
                .is_ok()
            {
                self.lite_block_fill += 1;
            }
        }
    }

    fn save_prefs_now(&mut self) {
        let p = Prefs {
            filters: Some(self.filters.clone()),
            download_dir: Some(self.download_dir_input.clone()),
            favorites: self.favorites.clone(),
            downloaded: self.downloaded.clone(),
            watched_history: self.watched_history.clone(),
            recent_searches: self.recent_searches.clone(),
            watchlist: self.watchlist.clone(),
            opened_counts: self.opened_counts.clone(),
            search_counts: self.search_counts.clone(),
        };
        save_prefs(&p);
        self.prefs_dirty = false;
        self.last_save = Instant::now();
    }

    fn visible_order(&mut self) -> Vec<usize> {
        let rev = self
            .tmdb_rev
            .load(std::sync::atomic::Ordering::Relaxed)
            / 25;
        let key = format!(
            "{}|{}|Explore|{}",
            self.catalog_version,
            query_key(&self.filters),
            if self.filters.genres.is_empty() { 0 } else { rev }
        );
        if key == self.order_cache_key {
            return self.visible_cache.clone();
        }
        // Filtro de gênero usa os mesmos buckets efetivos da Home/página
        // de gênero (site + TMDB + MAL + anime).
        let genre_ids: Option<HashSet<u64>> = if self.filters.genres.is_empty() {
            None
        } else {
            self.ensure_buckets();
            let mut ids = HashSet::new();
            for g in &self.filters.genres {
                let k = normalize_genre(g);
                if let Some(items) = self.genre_buckets.get(&k) {
                    for &ci in items {
                        if let Some(m) = self.catalog.get(ci) {
                            ids.insert(m.id);
                        }
                    }
                }
            }
            Some(ids)
        };
        // usa lite_catalog para filtros (mais rápido), mas retorna índices do catalog completo
        let mut v: Vec<usize> = (0..self.lite_catalog.len())
            .filter(|&i| {
                lite_movie_matches(
                    &self.lite_catalog[i],
                    &self.filters,
                    &self.favorites,
                    genre_ids.as_ref(),
                )
            })
            .map(|i| {
                let id = self.lite_catalog[i].id;
                self.catalog_index.get(&id).copied().unwrap_or(usize::MAX)
            })
            .filter(|&i| i != usize::MAX)
            .collect();
        let cat = &self.catalog;
        match self.filters.sort {
            SortMode::Recentes => v.sort_by(|&a, &b| cat[b].date.cmp(&cat[a].date)),
            SortMode::Nota => v.sort_by(|&a, &b| {
                cat[b]
                    .imdb
                    .partial_cmp(&cat[a].imdb)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            SortMode::Ano => v.sort_by(|&a, &b| {
                cat[b].year.cmp(&cat[a].year).then(cat[b].date.cmp(&cat[a].date))
            }),
            SortMode::Titulo => v.sort_by(|&a, &b| norm(&cat[a].title).cmp(&norm(&cat[b].title))),
        }
        self.order_cache_key = key;
        self.visible_cache = v.clone();
        v
    }

    /// Garante que ac_norms está paralelo a lite_catalog (título+original
    /// normalizados). Rebuild quando o catálogo muda de tamanho.
    fn ensure_ac_norms(&mut self) {
        if self.ac_norms.len() == self.lite_catalog.len() {
            return;
        }
        self.ac_norms = self
            .lite_catalog
            .iter()
            .map(|l| {
                let mut s = norm(&l.title);
                if let Some(o) = &l.title_orig {
                    s.push(' ');
                    s.push_str(&norm(o));
                }
                s
            })
            .collect();
    }

    /// Recalcula as sugestões do autocomplete só quando a query muda.
    /// Títulos normalizados ficam em cache (rebuild quando o catálogo cresce).
    fn refresh_autocomplete(&mut self) {
        let q = self.pending_filters.search.trim().to_string();
        if q == self.ac_key {
            return;
        }
        self.ac_key = q.clone();
        self.ac_results.clear();
        self.ensure_ac_norms();
        let qn = norm(&q);
        if qn.is_empty() {
            return;
        }
        let terms: Vec<&str> = qn.split_whitespace().collect();
        for (i, lite) in self.lite_catalog.iter().enumerate() {
            if terms.iter().all(|t| self.ac_norms[i].contains(*t)) {
                if let Some(&ci) = self.catalog_index.get(&lite.id) {
                    self.ac_results.push(ci);
                    if self.ac_results.len() >= 200 {
                        break;
                    }
                }
            }
        }
    }

    fn home_order(&mut self) -> Vec<usize> {
        // Home mostra sempre os títulos mais recentes, sem filtros
        let key = format!("{}|Home", self.catalog_version);
        if key == self.order_cache_key {
            return self.home_cache.clone();
        }
        // usa lite_catalog para ordenar, mas retorna índices do catalog completo
        let mut v: Vec<usize> = (0..self.lite_catalog.len())
            .map(|i| {
                let id = self.lite_catalog[i].id;
                self.catalog_index.get(&id).copied().unwrap_or(usize::MAX)
            })
            .filter(|&i| i != usize::MAX)
            .collect();
        v.sort_by(|&a, &b| self.catalog[b].date.cmp(&self.catalog[a].date));
        self.order_cache_key = key;
        self.home_cache = v.clone();
        v
    }

    /// Monta as fileiras da Home: "Para você" (gêneros inferidos das
    /// pesquisas recentes) + novidades por gênero. Cache por
    /// catalog_version + histórico de buscas, com rebuild throttled.
    fn build_home_rows(&mut self) {
        let key = format!(
            "{}|{}|{}|{}|{}",
            self.catalog_version,
            self.recent_searches.join("|"),
            self.media_tab,
            self.watchlist_rev,
            self.profile_rev
        );
        let want_series = self.media_tab == 2;
        let fresh = self.home_rows_key == key && !self.home_rows.is_empty();
        let throttled = self.home_rows_at.elapsed() < Duration::from_millis(1500);
        if fresh || (throttled && !self.home_rows.is_empty()) {
            return;
        }
        self.home_rows_key = key;
        self.home_rows_at = Instant::now();
        self.home_rows.clear();
        self.home_rows_shown = 0;
        if self.catalog.is_empty() {
            return;
        }
        self.ensure_buckets();
        self.ensure_ac_norms();

        // ---- "Para você": perfil do usuário — buscas frequentes +
        // títulos mais abertos/favoritados — PRIMEIRA fileira ----
        {
            // gêneros de interesse com peso
            let mut gscore: HashMap<String, f32> = HashMap::new();
            let mut excluded: HashSet<u64> = HashSet::new();
            // títulos mais abertos (frequência pesa, cap 5)
            let mut opened: Vec<(u64, u32)> = self
                .opened_counts
                .iter()
                .map(|(&id, &c)| (id, c))
                .collect();
            opened.sort_by(|a, b| b.1.cmp(&a.1));
            for (id, cnt) in opened.iter().take(25) {
                excluded.insert(*id);
                if let Some(&ci) = self.catalog_index.get(id) {
                    let w = (*cnt).min(5) as f32;
                    for g in effective_genres(&self.catalog[ci]) {
                        *gscore.entry(g).or_default() += w;
                    }
                }
            }
            // favoritos também revelam gosto (e saem da lista)
            for m in self.favorites.values() {
                excluded.insert(m.id);
                for g in effective_genres(m) {
                    *gscore.entry(g).or_default() += 3.0;
                }
            }
            // watchlist tem fileira própria — não repete aqui
            for &id in &self.watchlist {
                excluded.insert(id);
            }
            // buscas frequentes: match direto no catálogo + gêneros
            // dos títulos encontrados
            let mut direct: HashSet<usize> = HashSet::new();
            if !self.ac_norms.is_empty() {
                for q in self.recent_searches.iter().take(8) {
                    let qn = norm(q);
                    let terms: Vec<&str> = qn.split_whitespace().collect();
                    if terms.is_empty() {
                        continue;
                    }
                    let w =
                        (*self.search_counts.get(&qn).unwrap_or(&1)).min(6) as f32;
                    let mut cnt = 0;
                    for (i, lite) in self.lite_catalog.iter().enumerate() {
                        if cnt >= 25 {
                            break;
                        }
                        if terms.iter().all(|t| self.ac_norms[i].contains(*t)) {
                            if let Some(&ci) = self.catalog_index.get(&lite.id) {
                                direct.insert(ci);
                                for g in effective_genres(&self.catalog[ci]) {
                                    *gscore.entry(g).or_default() += w * 0.5;
                                }
                                cnt += 1;
                            }
                        }
                    }
                }
            }
            // score dos candidatos via buckets dos gêneros pontuados
            let buckets = &self.genre_buckets;
            let mut score: HashMap<usize, f32> = HashMap::new();
            for (g, w) in &gscore {
                if let Some(items) = buckets.get(g) {
                    for &i in items {
                        *score.entry(i).or_default() += *w;
                    }
                }
            }
            for &i in &direct {
                *score.entry(i).or_default() += 8.0;
            }
            let mut scored: Vec<(usize, f32)> = score
                .into_iter()
                .filter(|(i, _)| {
                    let m = &self.catalog[*i];
                    m.is_series == want_series && !excluded.contains(&m.id)
                })
                .collect();
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        self.catalog[b.0]
                            .imdb
                            .partial_cmp(&self.catalog[a.0].imdb)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
            let items: Vec<usize> =
                scored.into_iter().take(40).map(|(i, _)| i).collect();
            if items.len() >= 4 {
                self.home_rows.push(HomeRow {
                    label: "Para você".to_string(),
                    key: String::new(),
                    items,
                    hero: true,
                });
            }
        }

        // ---- "Assistir depois" ----
        let wl_items: Vec<usize> = self
            .watchlist
            .iter()
            .filter_map(|id| self.catalog_index.get(id).copied())
            .filter(|&i| self.catalog[i].is_series == want_series)
            .take(60)
            .collect();
        if !wl_items.is_empty() {
            self.home_rows.push(HomeRow {
                label: "Assistir depois".to_string(),
                key: String::new(),
                items: wl_items,
                hero: false,
            });
        }

        // fallback calculado antes do borrow imutável dos buckets
        let fallback_items: Vec<usize> = self
            .home_order()
            .into_iter()
            .filter(|&i| self.catalog[i].is_series == want_series)
            .take(60)
            .collect();
        let buckets = &self.genre_buckets;

        // ---- gêneros principais na ordem do KNOWN_GENRES ----
        let mut seen_keys = HashSet::new();
        for kg in KNOWN_GENRES {
            let g = normalize_genre(kg);
            if !seen_keys.insert(g.clone()) {
                continue;
            }
            if let Some(items) = buckets.get(&g) {
                let filtered: Vec<usize> = items
                    .iter()
                    .copied()
                    .filter(|&i| self.catalog[i].is_series == want_series)
                    .take(60)
                    .collect();
                if filtered.len() >= 6 {
                    self.home_rows.push(HomeRow {
                        label: (*kg).to_string(),
                        key: g,
                        items: filtered,
                        hero: false,
                    });
                }
            }
        }

        // fallback: catálogo sem gêneros suficientes → linha genérica
        if self.home_rows.is_empty() && !fallback_items.is_empty() {
            self.home_rows.push(HomeRow {
                label: "Lançamentos".to_string(),
                key: String::new(),
                items: fallback_items,
                hero: false,
            });
        }

        // chip de filtro rápido (ano/nota) — poda os itens de todas
        // as fileiras; fileira que sobra com poucos itens sai fora
        if self.home_chip != 0 {
            let cat = &self.catalog;
            let chip = self.home_chip;
            for row in &mut self.home_rows {
                row.items.retain(|&i| home_chip_match(&cat[i], chip));
            }
            self.home_rows.retain(|r| r.items.len() >= 4);
        }
    }

    /// Buckets catálogo→gênero normalizado, cache por catalog_version
    /// (rebuild throttled a 1.5s). Ordenados por data desc, máx. 60 itens.
    fn ensure_buckets(&mut self) {
        // rev do TMDB/MAL no cache entra na key: os buckets são realocados
        // conforme os dados oficiais chegam (TMDB gêneros + MAL gêneros).
        // QUANTIZADO (/25): o warm sobe 1 rev por filme — sem isso cada
        // chegada reescaneava o catálogo inteiro na UI a cada 1.5s e
        // congelava o app na página de gênero
        let rev = self.tmdb_rev.load(std::sync::atomic::Ordering::Relaxed);
        let key = format!("{}|{}", self.catalog_version, rev / 25);
        let fresh = self.buckets_key == key && !self.genre_buckets.is_empty();
        let throttled = self.buckets_at.elapsed() < Duration::from_millis(1500);
        if fresh || (throttled && !self.genre_buckets.is_empty()) {
            return;
        }
        self.buckets_key = key;
        self.buckets_at = Instant::now();
        self.genre_buckets.clear();
        if self.catalog.is_empty() {
            return;
        }
        for (i, m) in self.catalog.iter().enumerate() {
            // gêneros efetivos: tags do site + gêneros oficiais TMDB
            // (cache) + gêneros MAL (só anime), já canonicalizados e
            // separados em gêneros principais (sem buckets fantasmas).
            for ng in effective_genres(m) {
                self.genre_buckets.entry(ng).or_default().push(i);
            }
        }
        for v in self.genre_buckets.values_mut() {
            v.sort_by(|&a, &b| self.catalog[b].date.cmp(&self.catalog[a].date));
            // SEM truncate: o corte em 400 por data faminto as séries —
            // lançamentos recentes são quase só filmes, então gêneros
            // como terror/suspense ficavam com 0 séries no bucket e a
            // página "Ver todos › Séries" renderizava vazia. Os consumidores
            // já limitam sozinhos (cand.take(300), home.take(60)).
        }
    }

    /// Fileiras da página de gênero: sub-gêneros do gênero principal.
    /// O scoring roda em thread — o pool completo de candidatos ×
    /// centenas de keywords congelava a UI a cada rebuild.
    fn build_genre_rows(&mut self, main: &str) {
        // rev do TMDB no cache entra na key: fileiras melhoram
        // progressivamente conforme a thread de pré-aquecimento traz dados.
        // Quantizado (/15) — o warm sobe 1 rev por filme e disparava
        // recompute+clone de 300 filmes a cada 1.5s
        let rev = self.tmdb_rev.load(std::sync::atomic::Ordering::Relaxed);
        let want_series = self.media_tab == 2;
        let key = format!(
            "g|{}|{}|{}|{}",
            main,
            self.media_tab,
            self.catalog_version,
            rev / 15
        );
        let fresh = self.genre_rows_key == key && !self.genre_rows.is_empty();
        let pending = self
            .genre_rows_pending
            .as_ref()
            .map(|p| p.0 == key)
            .unwrap_or(false);
        let throttled = self.genre_rows_at.elapsed() < Duration::from_millis(1500);
        if fresh || pending || (throttled && !self.genre_rows.is_empty()) {
            return;
        }
        self.genre_rows_key = key.clone();
        self.genre_rows_at = Instant::now();
        // fileiras novas → zera slide/"Ver todos" das fileiras 'g*'
        // (as 'h*' da Home são preservadas)
        self.row_scroll.retain(|k, _| !k.starts_with('g'));
        self.vt_rects.retain(|k, _| !k.starts_with('g'));
        self.ensure_buckets();
        let Some(main_items) = self.genre_buckets.get(main).cloned() else {
            self.genre_rows.clear();
            self.genre_rows_shown = 0;
            self.genre_rows_loading = false;
            return;
        };
        let cand: Vec<usize> = main_items
            .iter()
            .copied()
            .filter(|&i| self.catalog[i].is_series == want_series)
            .take(300)
            .collect();
        if cand.is_empty() {
            self.genre_rows.clear();
            self.genre_rows_shown = 0;
            self.genre_rows_loading = false;
            return;
        }
        let movies: Vec<Movie> = cand.iter().map(|&i| self.catalog[i].clone()).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        let key_t = key.clone();
        let main_t = main.to_string();
        std::thread::spawn(move || {
            let rows = compute_genre_rows(&main_t, want_series, &movies);
            let _ = tx.send((key_t, rows));
        });
        self.genre_rows_rx = Some(rx);
        self.genre_rows_pending = Some((key, main.to_string(), cand));
        self.genre_rows.clear();
        self.genre_rows_shown = 0;
        self.genre_rows_loading = true;
    }

    /// Página de um gênero principal: fileiras de sub-gêneros.
    fn genre_page(&mut self, ui: &mut egui::Ui, key: &str) {
        if tab_button(ui, Icon::Back, "Voltar", false).clicked() {
            self.go_page(Page::Home, AnimMode::Pop, None);
        }
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Tipo:")
                    .size(13.5)
                    .color(egui::Color32::from_rgb(176, 182, 206)),
            );
            if ui
                .selectable_label(self.media_tab == 1, "Filmes")
                .clicked()
            {
                self.media_tab = 1;
            }
            if ui
                .selectable_label(self.media_tab == 2, "Séries")
                .clicked()
            {
                self.media_tab = 2;
            }
        });
        ui.add_space(4.0);
        self.build_genre_rows(key);
        // pré-aquece TMDB em background (1x por gênero+tipo): as fileiras
        // melhoram sozinhas conforme os keywords chegam — UI nunca trava
        let warm_key = format!("{key}|{}", self.media_tab);
        if !self.tmdb_warm.contains(&warm_key) {
            self.tmdb_warm.insert(warm_key);
            let rev = self.tmdb_rev.clone();
            let ctx = ui.ctx().clone();
            let want_series = self.media_tab == 2;
            let ms: Vec<Movie> = self
                .genre_buckets
                .get(key)
                .map(|v| {
                    v.iter()
                        .filter(|&&i| self.catalog[i].is_series == want_series)
                        .take(120)
                        .map(|&i| self.catalog[i].clone())
                        .collect()
                })
                .unwrap_or_default();
            if !ms.is_empty() {
                let warm_mal = key == "anime";
                std::thread::spawn(move || {
                    for m in &ms {
                        if crate::tmdb::cached(m).is_none() {
                            let _ = crate::tmdb::fetch_and_cache(m);
                            rev.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            ctx.request_repaint();
                        }
                        // anime: pré-aquece cache do MyAnimeList (Jikan)
                        if warm_mal && crate::mal::cached(m).is_none() {
                            let _ = crate::mal::fetch_and_cache(m);
                            rev.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            ctx.request_repaint();
                        }
                    }
                });
            }
        }
        ui.add_space(6.0);
        genre_pill(ui, key, &genre_label(key));
        ui.add_space(12.0);
        if self.genre_rows.is_empty() {
            if self.genre_rows_loading {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(
                        egui::RichText::new("Carregando…")
                            .italics()
                            .color(egui::Color32::GRAY),
                    );
                });
            } else {
                ui.label(
                    egui::RichText::new("Nenhum título encontrado neste gênero.")
                        .italics()
                        .color(egui::Color32::GRAY),
                );
            }
        } else {
            self.draw_rows(ui, true);
        }
    }

    /// Desenha as fileiras (Home ou página de gênero) em ScrollArea próprio.
    /// `genre_page` escolhe qual conjunto de rows usar e esconde o "Ver todos".
    fn draw_rows(&mut self, ui: &mut egui::Ui, genre_page: bool) {
        let n_total = if genre_page {
            self.genre_rows.len()
        } else {
            self.home_rows.len()
        };
        if n_total == 0 {
            return;
        }
        // fileiras renderizam EM BLOCOS (Home e gênero): começa com
        // ~4 e o sentinela no fim expande +4 quando entra na viewport.
        // Desenhar todas as fileiras (centenas de cards) todo frame
        // era o que congelava a UI
        // cont ador local: &mut self.campo viveria durante o closure
        // do ScrollArea e brigaria com os borrows de self lá dentro —
        // escreve de volta depois do show
        let mut shown_val = if genre_page {
            self.genre_rows_shown
        } else {
            self.home_rows_shown
        };
        let n = shown_val.max(4).min(n_total);
        let mut clicked: Option<(usize, egui::Rect)> = None;
        let mut nav: Option<String> = None;
        // largura EXTERNA do scroll (estável): inner_rect varia quando
        // a barra de rolagem aparece/some e geraria "resize" falso
        let outer_w = ui.available_width();
        let mut sa = egui::ScrollArea::vertical()
            .id_salt(if genre_page { "genre_rows" } else { "home_rows" })
            .auto_shrink([false, false]);
        // correção de scroll pós-resize (ver rows_scroll_mem abaixo)
        if let Some(fix) = self.rows_scroll_fix.take() {
            sa = sa.scroll_offset(egui::vec2(0.0, fix));
        }
        let out = sa.show(ui, |ui| {
                for ri in 0..n {
                    let row = if genre_page {
                        self.genre_rows[ri].clone()
                    } else {
                        self.home_rows[ri].clone()
                    };
                    let (c, g) = self.home_row(ui, &row, ri, !genre_page, 1.0);
                    if c.is_some() {
                        clicked = c;
                    }
                    if g.is_some() {
                        nav = g;
                    }
                    ui.add_space(16.0);
                }
                // sentinela do próximo bloco — expande quando visível
                if n < n_total {
                    ui.add_space(8.0);
                    let (srect, _sresp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 30.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().text(
                        srect.center(),
                        egui::Align2::CENTER_CENTER,
                        "carregando mais…",
                        egui::FontId::proportional(12.0),
                        egui::Color32::GRAY,
                    );
                    if ui.is_rect_visible(srect) {
                        shown_val = (shown_val + 4).min(n_total);
                    }
                }
            });
        if genre_page {
            self.genre_rows_shown = shown_val;
        } else {
            self.home_rows_shown = shown_val;
        }
        // resize horizontal → cards mudam de tamanho → a altura do
        // conteúdo muda → o offset em px puro pularia a vista.
        // Comparando a LARGURA do viewport: só dispara em resize
        // real (a expansão de blocos da página de gênero muda a
        // altura mas não a largura, então não gera correção falsa).
        // A correção preserva a FRAÇÃO do scroll e é aplicada no
        // próximo frame via rows_scroll_fix.
        let w_now = outer_w;
        let ch = out.content_size.y;
        let off = out.state.offset.y;
        let vh = out.inner_rect.height();
        if let Some((pw, pch, poff, pvh)) = self.rows_scroll_mem {
            if (pw - w_now).abs() > 2.0 {
                let old_max = (pch - pvh).max(0.0);
                let new_max = (ch - vh).max(0.0);
                let frac = if old_max > 1.0 {
                    poff / old_max
                } else {
                    0.0
                };
                self.rows_scroll_fix =
                    Some((frac * new_max).clamp(0.0, new_max));
            }
        }
        self.rows_scroll_mem = Some((w_now, ch, off, vh));
        if let Some(g) = nav {
            self.go_page(Page::Genre(g), AnimMode::Push, None);
        }
        if let Some((i, rect)) = clicked {
            self.go_page(
                Page::Detail(self.catalog[i].clone()),
                AnimMode::Push,
                Some(rect),
            );
        }
    }

    /// Uma fileira: pill de gênero + cards que preenchem a largura
    /// (20px de margem nas bordas, gap 12px) + "Ver todos" acima do
    /// último card + setas ‹ › na borda inferior dele quando há mais
    /// itens. A quantidade de cards e a largura se ajustam à janela:
    /// encolheu → menos cards por fileira.
    /// Retorna (card clicado, chave de gênero pra navegar).
    fn home_row(
        &mut self,
        ui: &mut egui::Ui,
        row: &HomeRow,
        row_id: usize,
        show_expand: bool,
        card_scale: f32,
    ) -> (Option<(usize, egui::Rect)>, Option<String>) {
        if row.items.is_empty() {
            return (None, None);
        }
        // id único da fileira: label pode repetir/vazio na página de
        // gênero — sem isso várias fileiras compartilhariam o mesmo
        // scroll/"Ver todos"/setas
        let rid = format!("{}{}", if show_expand { 'h' } else { 'g' }, row_id);
        // fileira hero ("Para você"): o 1º item vira banner largo e a
        // fileira deslizante usa o resto — hero não desliza
        let hero_idx = if row.hero && row.items.len() > 1 {
            row.items.first().copied()
        } else {
            None
        };
        let items: &[usize] = if hero_idx.is_some() {
            &row.items[1..]
        } else {
            &row.items[..]
        };
        let len = items.len();
        let avail = ui.available_width();
        let poster_res = self.poster_resolver(ui.ctx());
        let margin = 20.0f32;
        let gap = 12.0f32;
        // cor do gênero da fileira tinge glow/borda/badge dos cards
        let card_tint = if row.key.is_empty() {
            ACCENT
        } else {
            genre_style(&row.key).1
        };

        // maximiza N tal que a largura de cada card fica >= 140px;
        // `extra` reserva espaço extra (a seta de rotação da fileira)
        let fit = |extra: f32| -> (usize, f32) {
            let min_w = 140.0 * card_scale;
            let mut n = 1usize;
            while n < len {
                let nx = n + 1;
                let wnx = (avail - margin * 2.0 - extra
                    - (nx as f32 - 1.0) * gap)
                    / nx as f32;
                if wnx >= min_w {
                    n = nx;
                } else {
                    break;
                }
            }
            let w = ((avail - margin * 2.0 - extra
                - (n as f32 - 1.0) * gap)
                / n as f32)
                .clamp(120.0 * card_scale, 230.0 * card_scale);
            (n, w)
        };
        // setas ‹ › flutuam sobre a borda do último card —
        // não reservam espaço na fileira
        let (n, w) = fit(0.0);
        let has_arrow = len > n;
        let shown = n.min(len);

        let mut nav = None;
        // header: pill do gênero alinhada com a fileira de cards (10px)
        ui.horizontal(|ui| {
            ui.add_space(margin);
            genre_pill(ui, &row.key, &row.label);
        });
        // "Ver todos" é pintado ANTES da fileira de cards → o zoom do
        // último card no hover fica numa camada acima do botão. A
        // posição vem do rect cacheado do frame anterior (1 frame de
        // lag ao abrir/redimensionar — imperceptível).
        if show_expand && !row.key.is_empty() {
            if let Some(lr) = self.vt_rects.get(&rid).copied() {
                let bw = 132.0;
                let bh = 36.0;
                let brect = egui::Rect::from_min_size(
                    egui::pos2(lr.max.x - bw, lr.min.y - bh - 5.0),
                    egui::vec2(bw, bh),
                );
                // new_child NÃO avança o cursor do pai — os cards
                // mantêm a posição e pintam por cima do botão
                let mut child = ui.new_child(
                    egui::UiBuilder::new().max_rect(brect),
                );
                {
                    let ui = &mut child;
                    let (r2, resp) =
                        ui.allocate_exact_size(brect.size(), egui::Sense::click());
                    let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
                    // fundo = cor viva do gênero da fileira; hover =
                    // matiz análogo (~35° na roda de cores)
                    let (_, gcol) = genre_style(&row.key);
                    let bg = mix_color(gcol, analogous(gcol, 35.0), hov.max(0.0));
                    let fg = egui::Color32::from_rgb(14, 12, 16);
                    let rad = egui::CornerRadius::same(18);
                    ui.painter().rect_filled(
                        r2.translate(egui::vec2(0.0, 3.0)),
                        rad,
                        egui::Color32::from_black_alpha(72),
                    );
                    ui.painter().rect_filled(r2, rad, bg);
                    let gloss = egui::Rect::from_min_max(
                        egui::pos2(r2.min.x + 14.0, r2.min.y + 3.0),
                        egui::pos2(r2.max.x - 14.0, r2.min.y + 9.0),
                    );
                    ui.painter().rect_filled(
                        gloss,
                        egui::CornerRadius::same(3),
                        egui::Color32::from_white_alpha((34.0 + 14.0 * hov) as u8),
                    );
                    ui.painter().rect_stroke(
                        r2,
                        rad,
                        egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_white_alpha(60),
                        ),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().text(
                        r2.center(),
                        egui::Align2::CENTER_CENTER,
                        "Ver todos ›",
                        egui::FontId::proportional(15.0),
                        fg,
                    );
                    if resp.clicked() {
                        nav = Some(row.key.clone());
                    }
                    resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                }
            }
        }
        ui.add_space(4.0);

        // ---- hero: 1º item da fileira vira banner largo ----
        let mut clicked = None;
        if let Some(hi) = hero_idx {
            ui.horizontal(|ui| {
                ui.add_space(margin);
                let hw = avail - margin * 2.0;
                let (hr, hresp) = ui.allocate_exact_size(
                    egui::vec2(hw, 208.0),
                    egui::Sense::click(),
                );
                let hov = ui.ctx().animate_bool(
                    hresp.id.with("hero_hov"),
                    hresp.hovered(),
                );
                let p = ui.painter();
                // fundo escuro + borda na cor do gênero no hover
                p.rect_filled(
                    hr,
                    egui::CornerRadius::same(12),
                    egui::Color32::from_rgb(22, 22, 30),
                );
                p.rect_stroke(
                    hr,
                    egui::CornerRadius::same(12),
                    egui::Stroke::new(
                        1.0_f32,
                        egui::Color32::from_rgba_unmultiplied(
                            card_tint.r(),
                            card_tint.g(),
                            card_tint.b(),
                            (50.0 + 140.0 * hov) as u8,
                        ),
                    ),
                    egui::StrokeKind::Inside,
                );
                let hm = &self.catalog[hi];
                // poster à esquerda (2:3)
                if let Some(pp) = poster_res.resolve(hm) {
                    let pr = egui::Rect::from_min_size(
                        hr.min + egui::vec2(8.0, 5.0),
                        egui::vec2(132.0, 198.0),
                    );
                    let url = pp.replace("/w500/", "/w342/");
                    egui::Image::new(url.as_str())
                        .fit_to_exact_size(pr.size())
                        .corner_radius(egui::CornerRadius::same(8))
                        .paint_at(ui, pr);
                }
                // textos à direita do poster
                let tx = hr.min.x + 8.0 + 132.0 + 18.0;
                let tw = hr.max.x - tx - 14.0;
                let mut ty = hr.min.y + 14.0;
                // título (até 2 linhas)
                let tg = p.layout(
                    hm.title.clone(),
                    egui::FontId::proportional(19.0),
                    egui::Color32::WHITE,
                    tw,
                );
                p.galley(egui::pos2(tx, ty), tg.clone(), egui::Color32::WHITE);
                ty += tg.size().y + 5.0;
                // meta: ano • imdb • gêneros • áudio
                let mut meta: Vec<String> = Vec::new();
                if let Some(y) = hm.year {
                    meta.push(y.to_string());
                }
                if let Some(r) = hm.imdb {
                    meta.push(format!("IMDb {r:.1}"));
                }
                let hg = site_display_genres(hm);
                if !hg.is_empty() {
                    meta.push(hg.join(", "));
                }
                meta.push(hm.audio.label().to_string());
                let mg = p.layout(
                    meta.join("   •   "),
                    egui::FontId::proportional(12.0),
                    egui::Color32::from_gray(195),
                    tw,
                );
                p.galley(
                    egui::pos2(tx, ty),
                    mg,
                    egui::Color32::from_gray(195),
                );
                ty += 18.0;
                // sinopse truncada (clipa em ~2 linhas)
                if let Some(s) = &hm.synopsis {
                    let sg = p.layout(
                        truncate(s, 200),
                        egui::FontId::proportional(12.0),
                        egui::Color32::from_gray(160),
                        tw,
                    );
                    let clip = egui::Rect::from_min_max(
                        egui::pos2(tx, ty),
                        egui::pos2(hr.max.x - 14.0, ty + 32.0),
                    );
                    p.with_clip_rect(clip).galley(
                        egui::pos2(tx, ty),
                        sg,
                        egui::Color32::from_gray(160),
                    );
                }
                // qualidades + selo "EM DESTAQUE" na cor do gênero
                if !hm.qualities.is_empty() {
                    let qg = p.layout_no_wrap(
                        hm.qualities.join("  "),
                        egui::FontId::proportional(11.0),
                        egui::Color32::from_gray(215),
                    );
                    p.galley(
                        egui::pos2(tx, hr.max.y - qg.size().y - 10.0),
                        qg,
                        egui::Color32::from_gray(215),
                    );
                }
                let tag = p.layout_no_wrap(
                    "✦ DESTAQUE".to_string(),
                    egui::FontId::proportional(10.5),
                    card_tint,
                );
                p.galley(
                    egui::pos2(hr.max.x - tag.size().x - 14.0, hr.min.y + 10.0),
                    tag,
                    card_tint,
                );
                if hresp.clicked() {
                    clicked = Some((hi, hr));
                }
                hresp.on_hover_cursor(egui::CursorIcon::PointingHand);
            });
            ui.add_space(10.0);
        }

        // offset contínuo por fileira: `cur` persegue `dst` com
        // easing → as setas ‹ › deslizam os cards em vez de pular
        let cur = {
            let sc = self
                .row_scroll
                .entry(rid.clone())
                .or_insert((0.0, 0.0));
            let dt = ui.ctx().input(|i| i.stable_dt);
            sc.0 += (sc.1 - sc.0) * (dt * 7.0).min(1.0);
            if (sc.1 - sc.0).abs() < 0.002 {
                sc.0 = sc.1;
                sc.1 = sc.1.rem_euclid(len as f32);
                sc.0 = sc.1;
            }
            sc.0
        };
        let start = cur.floor() as i64;
        let frac = cur - start as f32;
        let pitch = w + gap;
        let shift = -frac * pitch;
        let row_left = ui.cursor().min.x;
        let cards_top = ui.cursor().min.y;
        // fileira vai num ui filho na posição fracionária — o clip é
        // herdado do ScrollArea, então os cards são cortados na borda.
        // O card extra só existe DURANTE o slide: em repouso (frac=0)
        // ele ficaria uma lasca (~8px) vazando pela direita
        let extra = if has_arrow && frac > 0.001 { 1 } else { 0 };
        // new_child em vez de allocate_new_ui: o min_rect do filho
        // deslizante se estende pros lados durante o slide e o
        // advance_after_rects do pai EXPANDE o cursor.x — todas as
        // fileiras abaixo recalculavam a largura dos cards ("tremor").
        // new_child não toca o cursor do pai; avançamos só na vertical.
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_size(
                    egui::pos2(row_left + margin + shift, cards_top),
                    egui::vec2(avail - margin, w * 1.5 + 52.0),
                ))
                .layout(egui::Layout::left_to_right(egui::Align::Min)),
        );
        {
            let ui = &mut child;
            // clip horizontal na área de conteúdo: os cards do
            // slide (inclusive o extra que entra pela direita)
            // nunca passam da lateral da janela
            let mut clip = ui.clip_rect();
            clip.min.x = row_left;
            clip.max.x = row_left + avail;
            ui.set_clip_rect(clip);
            ui.spacing_mut().item_spacing.x = gap;
            for k in 0..(shown + extra) {
                let u = start + k as i64;
                let idx = items[u.rem_euclid(len as i64) as usize];
                let poster = poster_res.resolve(&self.catalog[idx]);
                if let Some(r) = Self::draw_card(
                    ui,
                    &self.catalog[idx],
                    w,
                    &[],
                    card_tint,
                    poster.as_deref(),
                ) {
                    clicked = Some((idx, r));
                }
            }
        }
        let row_h = (child.min_rect().max.y - cards_top)
            .max(w * 1.5 + 24.0);
        // avança o cursor do pai só na vertical: o rect tem a mesma
        // faixa x do cursor atual → a expansão de cursor.x do
        // advance_after_rects vira no-op (não vaza o slide)
        let cur = ui.cursor();
        ui.advance_cursor_after_rect(egui::Rect::from_min_max(
            egui::pos2(cur.min.x, cards_top),
            egui::pos2(cur.max.x, cards_top + row_h),
        ));
        // rect do card na última posição visível — SEM o offset do
        // slide: "Ver todos" e as setas ficam PARADOS enquanto só a
        // fileira de cards desliza
        let lx = row_left + margin + (shown as f32 - 1.0) * pitch;
        let last_card = egui::Rect::from_min_size(
            egui::pos2(lx, cards_top),
            egui::vec2(w, w * 1.5 + 42.0),
        );
        self.vt_rects.insert(rid.clone(), last_card);
        // setas ‹ › menores flutuando na borda inferior do último
        // card — mesmo esquema do "Ver todos": fora do fluxo e
        // desenhadas depois, então ficam clicáveis por cima.
        // ‹ volta uma página de cards, › avança.
        let mut back = false;
        let mut fwd = false;
        if has_arrow {
            let (_, gcol) = genre_style(&row.key);
            let bw = 44.0f32;
            let bh = 32.0f32;
            let agap = 6.0f32;
            let total = bw * 2.0 + agap;
            let y = last_card.max.y - bh / 2.0;
            let x0 = last_card.max.x - total;
            for (i, dir) in [-1.0f32, 1.0].into_iter().enumerate() {
                let r = egui::Rect::from_min_size(
                    egui::pos2(x0 + i as f32 * (bw + agap), y),
                    egui::vec2(bw, bh),
                );
                let resp = ui.interact(
                    r,
                    ui.id().with(("edgearr", rid.as_str(), i)),
                    // click_and_drag: sem isso o ScrollArea interpretra
                    // o arrasto na seta como scroll da página inteira
                    egui::Sense::click_and_drag(),
                );
                let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
                let rad = egui::CornerRadius::same(16);
                if hov > 0.02 {
                    paint_radial_glow(
                        ui.painter(),
                        r.center(),
                        26.0,
                        22.0,
                        gcol,
                        (70.0 * hov) as u8,
                    );
                }
                ui.painter().rect_filled(
                    r.translate(egui::vec2(0.0, 2.0)),
                    rad,
                    egui::Color32::from_black_alpha((70.0) as u8),
                );
                ui.painter().rect_filled(
                    r,
                    rad,
                    mix_color(
                        egui::Color32::from_rgba_unmultiplied(8, 9, 16, 220),
                        gcol,
                        hov,
                    ),
                );
                ui.painter().rect_stroke(
                    r,
                    rad,
                    egui::Stroke::new(
                        1.0_f32,
                        mix_color(
                            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 42),
                            egui::Color32::from_white_alpha(90),
                            hov,
                        ),
                    ),
                    egui::StrokeKind::Inside,
                );
                let cc = r.center();
                let ch_col = mix_color(
                    egui::Color32::from_gray(226),
                    egui::Color32::from_rgb(14, 12, 16),
                    hov,
                );
                let (xa, xb) = if dir < 0.0 {
                    (cc.x + 7.0, cc.x - 6.0)
                } else {
                    (cc.x - 7.0, cc.x + 6.0)
                };
                for s in [-1.0f32, 1.0] {
                    ui.painter().line_segment(
                        [egui::pos2(xa, cc.y + s * 10.0), egui::pos2(xb, cc.y)],
                        egui::Stroke::new(3.4_f32, ch_col),
                    );
                }
                if resp.clicked() {
                    if dir < 0.0 {
                        back = true;
                    } else {
                        fwd = true;
                    }
                }
                resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            }
        }
        if back || fwd {
            // acumula no alvo — cliques rápidos seguidos continuam
            // o deslize na mesma direção sem "voltar" no meio
            let step = (fwd as i64 - back as i64) * shown as i64;
            let sc = self
                .row_scroll
                .entry(rid.clone())
                .or_insert((0.0, 0.0));
            sc.1 += step as f32;
        }
        (clicked, nav)
    }

    fn favorites_movies(&self) -> Vec<Movie> {
        let mut v: Vec<Movie> = self.favorites.values().cloned().collect();
        sort_movies(&mut v, self.filters.sort);
        v
    }

    fn toggle_fav(&mut self, m: &Movie) {
        if self.favorites.remove(&m.id).is_some() {
            self.toast = Some(("Removido dos favoritos".into(), Instant::now()));
        } else {
            self.favorites.insert(m.id, m.clone());
            self.toast = Some(("Adicionado aos favoritos".into(), Instant::now()));
        }
        self.prefs_dirty = true;
    }

    /// troca de página disparando a animação de transição
    fn go_page(&mut self, p: Page, mode: AnimMode, origin: Option<egui::Rect>) {
        // conta abertura de detalhe — alimenta a fileira "Para você"
        if let Page::Detail(m) = &p {
            *self.opened_counts.entry(m.id).or_default() += 1;
            self.profile_rev += 1;
            self.prefs_dirty = true;
        }
        self.anim_t = 0.0;
        self.anim_mode = mode;
        self.anim_origin = origin;
        self.page = p;
    }

    /// series_key com cache — evita regex por frame em milhares de títulos
    fn series_key_of(&self, title: &str) -> (String, Option<u8>) {
        if let Some(v) = self.sk_cache.borrow().get(title) {
            return v.clone();
        }
        let v = series_key(title);
        self.sk_cache.borrow_mut().insert(title.to_string(), v.clone());
        v
    }

    fn start_download(&mut self, m: &Movie) {
        self.start_download_magnet(m, m.magnet.as_deref());
    }

    /// baixa um magnet específico do post (posts têm vários:
    /// dublado/legendado/dual/qualidade como links separados)
    fn start_download_magnet(&mut self, m: &Movie, magnet: Option<&str>) {
        if let Some(magnet) = magnet {
            let name = match m.year {
                Some(y) => format!("{} ({y})", m.title),
                None => m.title.clone(),
            };
            self.enqueue_dl(
                magnet.to_string(),
                name,
                m.poster.clone(),
                // séries entram pausadas: packs têm todos os episódios —
                // o usuário escolhe quais quer na página de Downloads
                m.is_series,
            );
            self.toast = Some(("Download adicionado à fila".into(), Instant::now()));
            self.go_page(Page::Downloads, AnimMode::Tab, None);
        } else {
            self.toast = Some(("Este título não possui magnet link".into(), Instant::now()));
        }
    }

    /// Enfileira um download: se nada está baixando/resolvendo,
    /// dispara já; senão entra na fila (1 torrent por vez).
    fn enqueue_dl(
        &mut self,
        magnet: String,
        name: String,
        poster: Option<String>,
        paused: bool,
    ) {
        let busy = self.downloads.iter().any(|d| {
            matches!(d.state, DlState::Downloading | DlState::Resolving)
        });
        if !busy && self.dl_queue.is_empty() {
            let _ = self.tm.cmd_tx.send(Cmd::Add {
                magnet,
                name,
                poster,
                paused,
            });
            return;
        }
        self.dl_queue
            .push_back(QueuedDl { magnet, name, poster, paused });
        self.toast = Some((
            format!("Na fila de downloads ({})", self.dl_queue.len()),
            Instant::now(),
        ));
    }

    /// dispara o próximo da fila quando não há download ativo —
    /// roda a cada batch de status do motor torrent
    fn pump_dl_queue(&mut self) {
        if self.dl_queue.is_empty() {
            return;
        }
        let busy = self.downloads.iter().any(|d| {
            matches!(d.state, DlState::Downloading | DlState::Resolving)
        });
        if busy {
            return;
        }
        if let Some(q) = self.dl_queue.pop_front() {
            let _ = self.tm.cmd_tx.send(Cmd::Add {
                magnet: q.magnet,
                name: q.name,
                poster: q.poster,
                paused: q.paused,
            });
            self.toast = Some((
                format!("Próximo da fila iniciado ({})", self.dl_queue.len()),
                Instant::now(),
            ));
        }
    }

    // ---------------- UI ----------------

    fn audio_badge_color(a: AudioType) -> egui::Color32 {
        match a {
            AudioType::Dublado => egui::Color32::from_rgb(46, 160, 80),
            AudioType::Dual => egui::Color32::from_rgb(60, 120, 220),
            AudioType::Legendado => egui::Color32::from_rgb(120, 120, 130),
            AudioType::Desconhecido => egui::Color32::from_gray(90),
        }
    }

    /// desenha um card; retorna o rect se clicado. Sem self: só usa ui.
    /// Hover animado: zoom sutil no poster, borda accent com glow,
    /// overlay escurecendo e infos surgindo com fade + drift.
    fn draw_card(
        ui: &mut egui::Ui,
        m: &Movie,
        w: f32,
        hl: &[String],
        tint: egui::Color32,
        poster: Option<&str>,
    ) -> Option<egui::Rect> {
        let h = w * 1.5;
        let total_h = h + 42.0;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(w, total_h), egui::Sense::click());
        let r = egui::CornerRadius::same(10);

        // 0.0 → 1.0 suave enquanto o mouse está em cima
        let hov = ui
            .ctx()
            .animate_bool(response.id.with("hov"), response.hovered());
        response.clone().on_hover_cursor(egui::CursorIcon::PointingHand);

        // sombra de elevação: o card "flutua" sobre os vizinhos no hover
        if hov > 0.01 {
            let sh = rect.expand(hov * 5.0).translate(egui::vec2(0.0, hov * 8.0));
            for i in 0..4 {
                let a = (hov * (22.0 - i as f32 * 5.0)) as u8;
                ui.painter().rect_filled(
                    sh.translate(egui::vec2(0.0, i as f32 * 3.0)),
                    egui::CornerRadius::same(16),
                    egui::Color32::from_black_alpha(a),
                );
            }
        }

        // ---- poster com zoom + leve elevação no hover ----
        let zoom = 1.0 + 0.06 * hov;
        let poster_center =
            rect.min + egui::vec2(w / 2.0, h / 2.0 - 3.0 * hov);
        let poster_size = egui::vec2(w, h) * zoom;
        let poster_rect = egui::Rect::from_center_size(poster_center, poster_size);
        if let Some(p) = poster {
            // w342 é suficiente para cards (~200px) e baixa ~4x menos que w500
            let img_url = p.replace("/w500/", "/w342/");
            // estado do load: try_load_image é a mesma chamada que o
            // Image faz internamente (idempotente) — consulta se a
            // textura já está pronta pra decidir o spinner
            let loading = matches!(
                ui.ctx().try_load_image(
                    img_url.as_str(),
                    egui::load::SizeHint::Size(
                        poster_size.x.round() as u32,
                        poster_size.y.round() as u32,
                    ),
                ),
                Ok(egui::load::ImagePoll::Pending { .. })
            );
            // placeholder escuro dentro do perímetro do card (sem o
            // zoom do hover) + shimmer varrendo enquanto baixa
            let ph_rect =
                egui::Rect::from_min_size(rect.min, egui::vec2(w, h));
            ui.painter().rect_filled(ph_rect, r, egui::Color32::from_rgb(30, 32, 48));
            if loading {
                // varredura de luz: faixa clara movendo-se da esquerda
                // pra direita, com fase diferente por card
                let t = ui.ctx().input(|i| i.time) as f32;
                let seed = (rect.min.x * 0.37 + rect.min.y * 0.11).fract();
                let off = ((t * 110.0 + seed * w) % (w + 160.0)) - 80.0;
                for i in 0..14 {
                    let x = rect.min.x + i as f32 * (w / 14.0);
                    let d = (x - (rect.min.x + off)).abs();
                    let a = (56.0 * (1.0 - d / 55.0).max(0.0)) as u8;
                    if a > 2 {
                        ui.painter().rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(x, rect.min.y),
                                egui::vec2(w / 14.0 + 1.0, h),
                            ),
                            r,
                            egui::Color32::from_white_alpha(a),
                        );
                    }
                }
                // anima o shimmer — repaint só enquanto houver load
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
            }
            let img = egui::Image::new(img_url.as_str())
                .fit_to_exact_size(poster_size)
                .corner_radius(r)
                .show_loading_spinner(false);
            // paint_at não avança o layout — ui.put avançava o cursor
            // e o poster com zoom empurrava os cards vizinhos
            img.paint_at(ui, poster_rect);
            if loading {
                // rodinha pequena centralizada, dentro do card
                egui::Spinner::new()
                    .size(20.0)
                    .color(egui::Color32::GRAY)
                    .paint_at(
                        ui,
                        egui::Rect::from_center_size(
                            poster_center,
                            egui::vec2(22.0, 22.0),
                        ),
                    );
            }
        } else {
            ui.painter()
                .rect_filled(poster_rect, r, egui::Color32::from_rgb(30, 32, 48));
            ui.painter().text(
                poster_rect.center(),
                egui::Align2::CENTER_CENTER,
                &m.title,
                egui::FontId::proportional(13.0),
                egui::Color32::GRAY,
            );
        }

        // ---- borda: sutil sempre, accent + glow no hover ----
        let base_a = (36.0 + 54.0 * hov) as u8;
        ui.painter().rect_stroke(
            poster_rect,
            r,
            egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, base_a),
            ),
            egui::StrokeKind::Inside,
        );
        if hov > 0.02 {
            // glow externo: 4 anéis expandindo com alpha decaindo —
            // na cor do gênero da fileira (tint), não sempre accent
            let halo = poster_rect.expand(4.0);
            paint_radial_glow(
                ui.painter(),
                halo.center(),
                halo.width() * 0.62,
                halo.height() * 0.60,
                tint,
                (30.0 * hov) as u8,
            );
            for i in 0..4 {
                let grow = 2.0 + i as f32 * 2.5;
                let a = (42.0 * hov / (i as f32 + 1.0)) as u8;
                ui.painter().rect_stroke(
                    poster_rect.expand(grow),
                    r + egui::CornerRadius::same(3),
                    egui::Stroke::new(
                        1.4_f32,
                        egui::Color32::from_rgba_unmultiplied(
                            tint.r(),
                            tint.g(),
                            tint.b(),
                            a,
                        ),
                    ),
                    egui::StrokeKind::Outside,
                );
            }
            // borda principal no hover
            ui.painter().rect_stroke(
                poster_rect,
                r,
                egui::Stroke::new(
                    1.7_f32,
                    egui::Color32::from_rgba_unmultiplied(
                        tint.r(),
                        tint.g(),
                        tint.b(),
                        (240.0 * hov) as u8,
                    ),
                ),
                egui::StrokeKind::Inside,
            );
        }

        // ---- badges: IMDb (canto sup. dir.) + NOVO (canto sup. esq.) ----
        if let Some(rating) = m.imdb {
            // cor por faixa: >=8 verde, >=6 amarelo, <6 vermelho
            let bc = if rating >= 8.0 {
                egui::Color32::from_rgb(96, 226, 138)
            } else if rating >= 6.0 {
                egui::Color32::from_rgb(248, 190, 54)
            } else {
                egui::Color32::from_rgb(240, 98, 98)
            };
            let label = format!("★ {rating:.1}");
            let g = ui.painter().layout_no_wrap(
                label,
                egui::FontId::proportional(11.0),
                bc,
            );
            let bw = g.size().x + 14.0;
            let brect = egui::Rect::from_min_size(
                egui::pos2(poster_rect.max.x - bw - 6.0, poster_rect.min.y + 6.0),
                egui::vec2(bw, 20.0),
            );
            let brad = egui::CornerRadius::same(6);
            ui.painter().rect_filled(
                brect,
                brad,
                egui::Color32::from_black_alpha(208),
            );
            ui.painter().rect_stroke(
                brect,
                brad,
                egui::Stroke::new(
                    1.0_f32,
                    egui::Color32::from_rgba_unmultiplied(bc.r(), bc.g(), bc.b(), 95),
                ),
                egui::StrokeKind::Inside,
            );
            ui.painter().galley(
                egui::pos2(
                    brect.center().x - g.size().x * 0.5,
                    brect.center().y - g.size().y * 0.5 + 0.5,
                ),
                g,
                bc,
            );
        }
        if is_recent_date(&m.date) {
            let g = ui.painter().layout_no_wrap(
                "NOVO".to_string(),
                egui::FontId::proportional(10.5),
                egui::Color32::WHITE,
            );
            let bw = g.size().x + 14.0;
            let brect = egui::Rect::from_min_size(
                egui::pos2(poster_rect.min.x + 6.0, poster_rect.min.y + 6.0),
                egui::vec2(bw, 20.0),
            );
            let brad = egui::CornerRadius::same(6);
            let nbg = mix_color(tint, egui::Color32::from_rgb(10, 10, 16), 0.34);
            ui.painter().rect_filled(brect, brad, nbg);
            ui.painter().rect_stroke(
                brect,
                brad,
                egui::Stroke::new(
                    1.0_f32,
                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, 70),
                ),
                egui::StrokeKind::Inside,
            );
            ui.painter().galley(
                egui::pos2(
                    brect.center().x - g.size().x * 0.5,
                    brect.center().y - g.size().y * 0.5 + 0.5,
                ),
                g,
                egui::Color32::WHITE,
            );
        }

        // ---- título embaixo (sempre visível, clareia no hover) ----
        let title_rect = egui::Rect::from_min_max(
            egui::pos2(rect.min.x, rect.min.y + h + 4.0),
            rect.max,
        );
        let title_a = (232.0 + 23.0 * hov) as u8;
        let title_col =
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, title_a);
        let title_pos = egui::pos2(title_rect.min.x + 2.0, title_rect.min.y);
        let title_text = truncate(&m.title, 30);
        if hl.is_empty() {
            ui.painter().with_clip_rect(title_rect).text(
                title_pos,
                egui::Align2::LEFT_TOP,
                title_text,
                egui::FontId::proportional(13.0),
                title_col,
            );
        } else {
            // trechos que casam com a busca ficam na cor accent
            let galley = ui
                .painter()
                .layout_job(hl_layout_job(&title_text, hl, 13.0, title_col, ACCENT));
            ui.painter()
                .with_clip_rect(title_rect)
                .galley(title_pos, galley, title_col);
        }

        // ---- overlay + informações (fade + drift para cima) ----
        if hov > 0.02 {
            // véu em gradiente (mais escuro embaixo) para leitura do texto
            let scrim = poster_rect.shrink(0.5);
            paint_vertical_gradient(
                ui.painter(),
                scrim,
                egui::Color32::from_black_alpha((120.0 * hov) as u8),
                egui::Color32::from_black_alpha((218.0 * hov) as u8),
            );
            let pad = 10.0;
            // o bloco inteiro sobe suavemente enquanto aparece
            let drift = (1.0 - hov) * 10.0;
            let inner = poster_rect
                .shrink2(egui::vec2(pad, pad))
                .translate(egui::vec2(0.0, -drift));
            let cx = inner.center().x;
            // fade: reduz o alpha de uma cor conforme hov (0→1)
            let fade = |c: egui::Color32| -> egui::Color32 {
                egui::Color32::from_rgba_unmultiplied(
                    c.r(),
                    c.g(),
                    c.b(),
                    (c.a() as f32 * hov) as u8,
                )
            };

            // topo: título
            let tgal = ui.painter().layout_no_wrap(
                truncate(&m.title, 28),
                egui::FontId::proportional(14.5),
                fade(egui::Color32::WHITE),
            );
            let ty = inner.min.y + 4.0;
            ui.painter().galley(
                egui::pos2(cx - tgal.size().x / 2.0, ty),
                tgal,
                fade(egui::Color32::WHITE),
            );
            // gêneros logo abaixo do título
            let mg_disp = site_display_genres(m);
            if !mg_disp.is_empty() {
                let gc = fade(egui::Color32::from_gray(210));
                let g = ui.painter().layout_no_wrap(
                    truncate(&mg_disp.join(", "), 36),
                    egui::FontId::proportional(11.5),
                    gc,
                );
                ui.painter().galley(
                    egui::pos2(cx - g.size().x / 2.0, ty + 20.0),
                    g,
                    gc,
                );
            }

            // centro: nota IMDb maior
            let imdb_txt = m
                .imdb
                .map(|r| format!("{r:.1}"))
                .unwrap_or_else(|| "N/A".into());
            let ic = fade(egui::Color32::from_rgb(248, 190, 54));
            let ig = ui.painter().layout_no_wrap(
                imdb_txt,
                egui::FontId::proportional(32.0),
                ic,
            );
            let ig_size = ig.size();
            let iy = inner.center().y - ig_size.y / 2.0 - 8.0;
            ui.painter().galley(
                egui::pos2(cx - ig_size.x / 2.0, iy),
                ig,
                ic,
            );
            let ilc = fade(egui::Color32::from_gray(195));
            let il = ui.painter().layout_no_wrap(
                "IMDb".to_string(),
                egui::FontId::proportional(11.0),
                ilc,
            );
            ui.painter().galley(
                egui::pos2(cx - il.size().x / 2.0, iy + ig_size.y + 2.0),
                il,
                ilc,
            );

            // rodapé esquerdo: qualidade (acima) + tipo de áudio (embaixo)
            let mut ly = inner.max.y - 4.0;
            let audio_col = fade(Self::audio_badge_color(m.audio));
            let ag = ui.painter().layout_no_wrap(
                m.audio.label().to_string(),
                egui::FontId::proportional(12.0),
                audio_col,
            );
            let ag_size = ag.size();
            ly -= ag_size.y;
            ui.painter().galley(
                egui::pos2(inner.min.x + 2.0, ly),
                ag,
                audio_col,
            );
            if m.official_dub {
                let oc = fade(egui::Color32::from_rgb(96, 226, 138));
                let og = ui.painter().layout_no_wrap(
                    "Oficial".to_string(),
                    egui::FontId::proportional(10.5),
                    oc,
                );
                ui.painter().galley(
                    egui::pos2(inner.min.x + 2.0 + ag_size.x + 5.0, ly + 1.5),
                    og,
                    oc,
                );
            }
            // linha da qualidade (acima do áudio)
            if !m.qualities.is_empty() {
                let qc = fade(egui::Color32::from_gray(232));
                let qg = ui.painter().layout_no_wrap(
                    m.qualities.join("  "),
                    egui::FontId::proportional(11.5),
                    qc,
                );
                ly -= qg.size().y + 3.0;
                ui.painter().galley(
                    egui::pos2(inner.min.x + 2.0, ly),
                    qg,
                    qc,
                );
            }

            // rodapé direito: formato + idioma + tamanho + duração
            let mut right_lines: Vec<String> = Vec::new();
            if let Some(f) = &m.format {
                right_lines.push(f.clone());
            }
            if let Some(l) = &m.language {
                right_lines.push(l.clone());
            }
            if let Some(sz) = &m.size {
                right_lines.push(sz.clone());
            }
            if let Some(d) = &m.duration {
                right_lines.push(d.clone());
            }
            let rc = fade(egui::Color32::from_gray(208));
            let mut ry = inner.max.y - 4.0;
            for line in right_lines.iter().rev() {
                let g = ui.painter().layout_no_wrap(
                    line.clone(),
                    egui::FontId::proportional(11.0),
                    rc,
                );
                ry -= g.size().y + 2.0;
                let x = inner.max.x - g.size().x - 2.0;
                ui.painter().galley(egui::pos2(x, ry), g, rc);
            }
        }

        // ---- fade nas bordas do scroll: cards entrando/saindo do
        // viewport escurecem suavemente em vez de "cortar" seco ----
        let clip = ui.clip_rect();
        let fin = ((rect.bottom() - clip.top()) / 70.0).clamp(0.0, 1.0);
        let fout = ((clip.bottom() - rect.top()) / 70.0).clamp(0.0, 1.0);
        let edge = fin.min(fout);
        if edge < 0.999 {
            let a = ((1.0 - edge) * 215.0) as u8;
            ui.painter().with_clip_rect(rect).rect_filled(
                rect,
                egui::CornerRadius::same(10),
                egui::Color32::from_black_alpha(a),
            );
        }

        if response.hovered() && response.clicked() {
            Some(rect)
        } else {
            None
        }
    }

    /// grid virtualizado (só renderiza linhas visíveis).
    /// Retorna (índice do item, rect do card) se algum foi clicado.
    fn draw_grid(
        ui: &mut egui::Ui,
        items: &[Movie],
        order: &[usize],
        id_salt: &str,
        hl: &[String],
        pres: &PosterResolver,
    ) -> Option<(usize, egui::Rect)> {
        let avail = ui.available_width();
        let card_w = 176.0_f32; // passo horizontal alvo
        let cols = ((avail / card_w).floor() as usize).max(1);
        let spacing = 12.0;
        let col_w = (avail - spacing * (cols as f32 - 1.0)) / cols as f32;
        let poster_w = col_w.min(190.0);
        let row_h = poster_w * 1.5 + 42.0 + 8.0;
        let total_rows = order.len().div_ceil(cols);
        let mut clicked = None;

        egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .auto_shrink([false, false])
            .show_rows(ui, row_h, total_rows, |ui, row_range| {
                for row in row_range.clone() {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing;
                        for c in 0..cols {
                            let pos = row * cols + c;
                            if pos >= order.len() {
                                break;
                            }
                            let idx = order[pos];
                            let poster = pres.resolve(&items[idx]);
                            if let Some(r) = Self::draw_card(
                                ui,
                                &items[idx],
                                poster_w,
                                hl,
                                ACCENT,
                                poster.as_deref(),
                            ) {
                                clicked = Some((idx, r));
                            }
                        }
                    });
                }
                // pré-carrega ~3 linhas abaixo (e acima) da área visível:
                // widgets de 1px fora da tela — disparam o load sem aparecer
                let pre = cols * 3;
                let below = row_range.end..(row_range.end + pre).min(order.len());
                let above = row_range.start.saturating_sub(pre)..row_range.start;
                for pos in below.chain(above) {
                    if let Some(p) = pres.resolve(&items[order[pos]]) {
                        let url = p.replace("/w500/", "/w342/");
                        let r = egui::Rect::from_min_size(
                            egui::pos2(-4000.0, -4000.0),
                            egui::vec2(1.0, 1.0),
                        );
                        ui.put(
                            r,
                            egui::Image::new(url.as_str())
                                .fit_to_exact_size(egui::vec2(1.0, 1.0)),
                        );
                    }
                }
            });
        clicked
    }

    /// Feedback global da atualização do catálogo: pílula flutuante
    /// abaixo da top bar (visível em qualquer página), com fase atual,
    /// barra animada, páginas processadas e novos títulos captados.
    /// Permanece alguns segundos após o fim mostrando o resumo/erro.
    fn draw_sync_feedback(&self, ctx: &egui::Context) {
        use egui::{pos2, vec2, Align2, Color32 as C, FontId};
        const SUMMARY_SHOW_SECS: f32 = 8.0;
        const SUMMARY_FADE_SECS: f32 = 0.8;
        let summary = self
            .sync_summary
            .as_ref()
            .filter(|s| s.at.elapsed().as_secs_f32() < SUMMARY_SHOW_SECS);
        let running = self.fetch_running;
        if !running && summary.is_none() {
            return;
        }
        if running {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
        let t = ctx.input(|i| i.time) as f32;
        let (alpha, slide) = if running {
            let age = self
                .fetch_started
                .map(|s| s.elapsed().as_secs_f32())
                .unwrap_or(0.0);
            let k = (age / 0.22).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - k).powi(3);
            (eased, (1.0 - eased) * -12.0)
        } else {
            let s = summary.unwrap();
            let age = s.at.elapsed().as_secs_f32();
            let k = (age / 0.2).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - k).powi(3);
            let fade = ((SUMMARY_SHOW_SECS - age) / SUMMARY_FADE_SECS).clamp(0.0, 1.0);
            (eased.min(fade), (1.0 - eased) * -10.0)
        };
        let a8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0) as u8;
        let col_a = |c: C, a: f32| -> C {
            C::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a8(a))
        };
        let mint = C::from_rgb(74, 222, 164);
        let err_red = C::from_rgb(255, 104, 112);
        let accent = ACCENT_SOFT;
        let is_done = !running;
        let mut is_error = false;
        if is_done {
            let s = summary.unwrap();
            let ok_pages = s.pages.saturating_sub(s.failed);
            is_error = s.error.is_some() || s.pages == 0 || ok_pages == 0;
        }
        let main_col = if !is_done {
            accent
        } else if is_error {
            err_red
        } else {
            mint
        };
        let card_w = (ctx.screen_rect().width() - 32.0).clamp(340.0, 560.0);
        let compact = card_w < 470.0;
        let total = self.loading_total;
        let frac = if running {
            if total > 0 {
                (self.loading_pages as f32 / total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            }
        } else {
            1.0
        };
        let has_new = if running {
            self.loading_new > 0
        } else {
            summary.map(|s| s.new_titles > 0).unwrap_or(false)
        };
        let n_dots = ((t * 2.2) as usize) % 3 + 1;
        let (title, pct_label, detail_left, detail_right) = if running {
            if total == 0 {
                (
                    format!("Conectando ao site{}", ".".repeat(n_dots)),
                    "aguarde".to_string(),
                    if compact {
                        "Preparando a atualização".to_string()
                    } else {
                        "Preparando a atualização do catálogo".to_string()
                    },
                    String::new(),
                )
            } else {
                let pct = (frac * 100.0).round() as u32;
                let left = if self.loading_retry > 0 {
                    if compact {
                        format!(
                            "{}/{} páginas  •  retentando {}",
                            self.loading_pages, total, self.loading_retry
                        )
                    } else {
                        format!(
                            "{} de {} páginas  •  reconectando {} que falharam",
                            self.loading_pages, total, self.loading_retry
                        )
                    }
                } else if compact {
                    format!("{}/{} páginas verificadas", self.loading_pages, total)
                } else {
                    format!(
                        "{} de {} páginas verificadas",
                        self.loading_pages, total
                    )
                };
                let right = if self.loading_new > 0 {
                    if compact {
                        format!("{} novos títulos", self.loading_new)
                    } else {
                        format!("{} novos títulos captados", self.loading_new)
                    }
                } else if compact {
                    "0 novos títulos".to_string()
                } else {
                    "0 novos títulos até agora".to_string()
                };
                (
                    "Atualizando catálogo".to_string(),
                    format!("{}%", pct),
                    left,
                    right,
                )
            }
        } else {
            let s = summary.unwrap();
            let ok_pages = s.pages.saturating_sub(s.failed);
            if is_error {
                let err = s.error.clone().unwrap_or_else(|| {
                    if s.pages == 0 {
                        "Nenhuma página foi baixada".into()
                    } else {
                        format!("Nenhuma das {} páginas pôde ser baixada", s.pages)
                    }
                });
                let right = if s.failed > 0 {
                    if compact {
                        format!("{} páginas com erro", s.failed)
                    } else {
                        format!("{} páginas falharam", s.failed)
                    }
                } else if compact {
                    "verifique a conexão".to_string()
                } else {
                    "verifique sua conexão".to_string()
                };
                (
                    "Falha ao atualizar o catálogo".to_string(),
                    "falhou".to_string(),
                    err,
                    right,
                )
            } else {
                let left = if s.failed > 0 {
                    if compact {
                        format!("{}/{} páginas", ok_pages, s.total)
                    } else {
                        format!(
                            "{} de {} páginas verificadas  •  {} falharam",
                            ok_pages, s.total, s.failed
                        )
                    }
                } else if s.truncated {
                    if compact {
                        format!("{} páginas  •  limite", s.total)
                    } else {
                        format!("{} páginas verificadas  •  limite do servidor", s.total)
                    }
                } else {
                    format!("{} páginas verificadas", s.total)
                };
                let right = if s.new_titles > 0 {
                    if compact {
                        format!("{} títulos novos", s.new_titles)
                    } else {
                        format!("{} novos títulos captados", s.new_titles)
                    }
                } else if compact {
                    "Sem novidades".to_string()
                } else {
                    "Nenhum título novo encontrado".to_string()
                };
                let title = if s.new_titles > 0 {
                    "Catálogo atualizado".to_string()
                } else {
                    "Catálogo já está atualizado".to_string()
                };
                (title, "100%".to_string(), left, right)
            }
        };
        let card_h = 86.0_f32;
        egui::Area::new(egui::Id::new("sync_feedback"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_TOP, vec2(0.0, 62.0 + slide))
            .interactable(false)
            .show(ctx, |ui| {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(card_w, card_h), egui::Sense::hover());
                let p = ui.painter();
                if alpha <= 0.01 {
                    return;
                }
                // halo + sombra
                paint_radial_glow(
                    p,
                    pos2(rect.center().x, rect.min.y + 6.0),
                    card_w * 0.42,
                    34.0,
                    main_col,
                    (52.0 * alpha) as u8,
                );
                for (i, a) in [(8.0_f32, 22.0_f32), (5.0, 28.0), (2.0, 36.0)] {
                    p.rect_filled(
                        rect.expand(i).translate(vec2(0.0, 4.0)),
                        egui::CornerRadius::same((16.0 + i) as u8),
                        C::from_rgba_unmultiplied(0, 0, 0, (a * alpha) as u8),
                    );
                }
                let rad = egui::CornerRadius::same(16);
                p.rect_filled(
                    rect,
                    rad,
                    C::from_rgba_unmultiplied(17, 19, 31, (246.0 * alpha) as u8),
                );
                p.rect_stroke(
                    rect,
                    rad,
                    egui::Stroke::new(
                        1.0_f32,
                        col_a(
                            mix_color(C::from_rgb(58, 62, 88), main_col, 0.38),
                            0.9 * alpha,
                        ),
                    ),
                    egui::StrokeKind::Inside,
                );
                p.rect_stroke(
                    rect.shrink(1.2),
                    egui::CornerRadius::same(15),
                    egui::Stroke::new(
                        1.0_f32,
                        C::from_rgba_unmultiplied(255, 255, 255, (7.0 * alpha) as u8),
                    ),
                    egui::StrokeKind::Inside,
                );
                let pad = 18.0_f32;
                let left = rect.min.x + pad;
                let right = rect.max.x - pad;
                let row1_cy = rect.min.y + 22.0;
                // ícone de estado
                let icon_c = pos2(left + 12.0, row1_cy);
                p.circle_filled(icon_c, 12.0, col_a(main_col, 0.15 * alpha));
                p.circle_stroke(
                    icon_c,
                    12.0,
                    egui::Stroke::new(1.0_f32, col_a(main_col, 0.45 * alpha)),
                );
                if running {
                    paint_refresh_icon(p, icon_c, 6.2, col_a(main_col, alpha), t * 4.6);
                } else if is_error {
                    let st = egui::Stroke::new(2.0_f32, col_a(main_col, alpha));
                    p.add(egui::Shape::line(
                        vec![icon_c + vec2(-3.4, -3.4), icon_c + vec2(3.4, 3.4)],
                        st,
                    ));
                    p.add(egui::Shape::line(
                        vec![icon_c + vec2(-3.4, 3.4), icon_c + vec2(3.4, -3.4)],
                        st,
                    ));
                } else {
                    p.add(egui::Shape::line(
                        vec![
                            icon_c + vec2(-4.2, 0.2),
                            icon_c + vec2(-1.2, 3.4),
                            icon_c + vec2(4.6, -3.2),
                        ],
                        egui::Stroke::new(2.0_f32, col_a(main_col, alpha)),
                    ));
                }
                // título
                let title_col = col_a(C::from_rgb(240, 242, 250), alpha);
                let title_g = p.layout_no_wrap(
                    title,
                    FontId::proportional(14.5),
                    title_col,
                );
                p.galley(
                    pos2(left + 32.0, row1_cy - title_g.size().y * 0.5),
                    title_g,
                    title_col,
                );
                // percentual/status à direita
                let small_status = pct_label == "aguarde" || pct_label == "falhou";
                let pct_col = if small_status {
                    col_a(C::from_rgb(176, 182, 206), alpha)
                } else {
                    col_a(mix_color(main_col, C::WHITE, 0.35), alpha)
                };
                let pct_g = p.layout_no_wrap(
                    pct_label,
                    FontId::proportional(if small_status { 12.5 } else { 16.0 }),
                    pct_col,
                );
                p.galley(
                    pos2(right - pct_g.size().x, row1_cy - pct_g.size().y * 0.5),
                    pct_g,
                    pct_col,
                );
                // trilho + preenchimento
                let track = egui::Rect::from_min_max(
                    pos2(left, rect.min.y + 40.0),
                    pos2(right, rect.min.y + 48.0),
                );
                let tr_rad = egui::CornerRadius::same(4);
                p.rect_filled(track, tr_rad, col_a(C::from_rgb(34, 37, 55), alpha));
                p.rect_stroke(
                    track,
                    tr_rad,
                    egui::Stroke::new(
                        1.0_f32,
                        C::from_rgba_unmultiplied(255, 255, 255, (10.0 * alpha) as u8),
                    ),
                    egui::StrokeKind::Inside,
                );
                if running && total == 0 {
                    // barra indeterminada enquanto o total de páginas
                    // ainda não chegou (conexão inicial)
                    let seg_w = (track.width() * 0.30).max(64.0);
                    let phase = (t * 0.55) % 1.0;
                    let x = track.min.x - seg_w + (track.width() + seg_w) * phase;
                    let seg = egui::Rect::from_min_max(
                        pos2(x.max(track.min.x), track.min.y),
                        pos2((x + seg_w).min(track.max.x), track.max.y),
                    );
                    if seg.width() > 1.0 {
                        p.with_clip_rect(track).rect_filled(
                            seg,
                            tr_rad,
                            col_a(main_col, 0.95 * alpha),
                        );
                    }
                } else if frac > 0.0 {
                    let fw = (track.width() * frac).clamp(8.0, track.width());
                    let fill =
                        egui::Rect::from_min_size(track.min, vec2(fw, track.height()));
                    if running {
                        paint_radial_glow(
                            p,
                            pos2(fill.max.x, track.center().y),
                            16.0,
                            10.0,
                            main_col,
                            (120.0 * alpha) as u8,
                        );
                    }
                    p.rect_filled(fill, tr_rad, col_a(main_col, 0.95 * alpha));
                    let gloss = egui::Rect::from_min_size(
                        fill.min + vec2(2.0, 1.2),
                        vec2((fill.width() - 4.0).max(0.0), 2.0),
                    );
                    if gloss.width() > 1.0 {
                        p.rect_filled(
                            gloss,
                            egui::CornerRadius::same(1),
                            C::from_rgba_unmultiplied(255, 255, 255, (58.0 * alpha) as u8),
                        );
                    }
                    if running && fill.width() > 12.0 {
                        let sw = (fill.width() * 0.22).clamp(8.0, 42.0);
                        let travel = fill.width() + sw;
                        let sx =
                            fill.min.x - sw + travel * ((t * 0.42 + 0.15) % 1.0);
                        let sweep = egui::Rect::from_min_max(
                            pos2(sx.max(fill.min.x + 1.0), fill.min.y + 1.0),
                            pos2((sx + sw).min(fill.max.x - 1.0), fill.max.y - 1.0),
                        );
                        if sweep.width() > 0.5 {
                            p.with_clip_rect(fill).rect_filled(
                                sweep,
                                egui::CornerRadius::same(3),
                                C::from_rgba_unmultiplied(
                                    255,
                                    255,
                                    255,
                                    (46.0 * alpha) as u8,
                                ),
                            );
                        }
                    }
                }
                // linha de detalhes: páginas à esquerda, novos à direita
                let row3_cy = rect.min.y + 65.0;
                let detail_col = col_a(C::from_rgb(170, 177, 202), alpha);
                let right_col = if detail_right.is_empty() {
                    detail_col
                } else if has_new && !is_error {
                    col_a(mix_color(mint, C::WHITE, 0.15), alpha)
                } else if is_error {
                    col_a(err_red, 0.95 * alpha)
                } else {
                    detail_col
                };
                let rg = p.layout_no_wrap(
                    detail_right,
                    FontId::proportional(12.2),
                    right_col,
                );
                let right_w = rg.size().x;
                p.galley(
                    pos2(right - right_w, row3_cy - rg.size().y * 0.5),
                    rg,
                    right_col,
                );
                let lg = p.layout_no_wrap(
                    detail_left,
                    FontId::proportional(12.2),
                    detail_col,
                );
                let max_left_w = (track.width()
                    - right_w
                    - if right_w > 0.5 { 14.0 } else { 0.0 })
                    .max(0.0);
                if lg.size().x <= max_left_w {
                    p.galley(
                        pos2(left, row3_cy - lg.size().y * 0.5),
                        lg,
                        detail_col,
                    );
                } else {
                    let clip = egui::Rect::from_min_max(
                        pos2(left, rect.min.y),
                        pos2(left + max_left_w, rect.max.y),
                    );
                    p.with_clip_rect(clip).galley(
                        pos2(left, row3_cy - lg.size().y * 0.5),
                        lg,
                        detail_col,
                    );
                }
            });
    }

    /// roleta de cartas interativa: posição contínua, drag com mouse,
    /// painel de descrição que encolhe na direção do card que sai
    fn card_fan(&mut self, ui: &mut egui::Ui, pool: &[Movie]) {
        if pool.is_empty() {
            return;
        }
        let avail = ui.available_width();
        let fan_h = 298.0_f32;
        let (full, _) =
            ui.allocate_exact_size(egui::vec2(avail, fan_h), egui::Sense::hover());
        // bloco abraça só o conjunto carta+painel, centralizado na página
        let fan_rect = egui::Rect::from_center_size(
            full.center(),
            egui::vec2(avail.min(880.0), fan_h),
        );

        let n_f = pool.len() as f32;
        let ni = pool.len();
        let slot = 92.0_f32; // px entre posições do leque

        // ---- drag da roleta (1 interact pra área toda) ----
        let fan_resp = ui.interact(
            fan_rect,
            ui.id().with("fan_area"),
            egui::Sense::click_and_drag(),
        );
        if fan_resp.drag_started() {
            self.fan_dragging = true;
            self.fan_pos_at_start = self.fan_pos;
            self.fan_drag_acc = 0.0;
            self.hero_dt = 0.0;
        }
        if self.fan_dragging {
            self.fan_drag_acc += -fan_resp.drag_delta().x;
            let p = self.fan_pos_at_start + self.fan_drag_acc / slot;
            self.fan_pos = p;
            self.fan_goal = p;
            if fan_resp.drag_stopped() {
                self.fan_dragging = false;
                self.fan_goal = self.fan_pos.round();
            }
        } else {
            // easing suave em direção ao goal (auto-avanço ou soltar drag)
            let diff = self.fan_goal - self.fan_pos;
            if diff.abs() > 0.0005 {
                let dt = ui.ctx().input(|i| i.stable_dt);
                self.fan_pos += diff * (dt * 5.0).min(1.0);
            }
        }
        // grupo [carta]+[painel] centralizado (carta um pouco à esquerda)
        let cx = fan_rect.center().x - 110.0;
        let cy = fan_rect.center().y;
        let cr = egui::CornerRadius::same(14);

        // posição relativa de cada carta (wrap para [-n/2, n/2))
        let mut rels: Vec<(usize, f32)> = (0..ni)
            .map(|j| {
                let mut rel = j as f32 - self.fan_pos;
                rel -= (rel / n_f).round() * n_f;
                (j, rel)
            })
            .collect();
        rels.sort_by(|a, b| {
            b.1.abs()
                .partial_cmp(&a.1.abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // rels está ordenado do mais distante pro mais próximo →
        // a carta da frente é a ÚLTIMA (menor |rel|)
        let (front_j, front_rel) = *rels.last().unwrap();
        let fm = pool[front_j].clone();
        let poster_res = self.poster_resolver(ui.ctx());

        let mut detail_idx: Option<usize> = None;
        let mut dl_idx: Option<usize> = None;
        let mut hits: Vec<(usize, egui::Rect)> = Vec::new();

        ui.scope(|ui| {
            ui.set_clip_rect(fan_rect);

            // iluminação de fundo do carrossel: halos coloridos pelo
            // gênero do título em destaque + brilho azulado de apoio
            let t_now = ui.input(|i| i.time) as f32;
            let front_acc = movie_accent(&fm);
            let pulse = 0.82 + 0.18 * (t_now * 1.35).sin();
            paint_radial_glow(
                ui.painter(),
                egui::pos2(cx + front_rel * slot, cy + 6.0),
                240.0,
                165.0,
                front_acc,
                (46.0 * pulse) as u8,
            );
            paint_radial_glow(
                ui.painter(),
                egui::pos2(cx + 230.0, cy + 16.0),
                250.0,
                145.0,
                egui::Color32::from_rgb(86, 74, 214),
                32,
            );
            paint_radial_glow(
                ui.painter(),
                egui::pos2(cx - 190.0, cy + 20.0),
                170.0,
                120.0,
                egui::Color32::from_rgb(229, 9, 20),
                22,
            );

            // ---- cartas do leque (de trás pra frente) ----
            for &(j, rel) in &rels {
                let ar = rel.abs();
                if ar > 2.3 {
                    continue;
                }
                let m = &pool[j];
                let fa = (1.0 - ar * 2.0).clamp(0.0, 1.0); // "frontness"
                let sc = 1.0 - ar.min(2.0) * 0.085;
                let cw = 195.0_f32 * sc;
                let ch = 280.0_f32 * sc;
                let x = cx + rel * slot;
                let y = cy - ar * 13.0 + rel * rel * 2.2; // arco do leque
                let r =
                    egui::Rect::from_center_size(egui::pos2(x, y), egui::vec2(cw, ch));
                hits.push((j, r));
                let is_front = j == front_j;

                // sombra projetada (mais forte na carta da frente)
                ui.painter().rect_filled(
                    r.translate(egui::vec2(0.0, 9.0 + 4.0 * fa)).expand(2.0),
                    egui::CornerRadius::same(18),
                    egui::Color32::from_black_alpha((34.0 + 56.0 * fa) as u8),
                );
                ui.painter()
                    .rect_filled(r, cr, egui::Color32::from_rgb(22, 24, 38));
                if let Some(p) = poster_res.resolve(m) {
                    let url = p.replace("/w500/", "/w342/");
                    let irect = r.shrink(5.0);
                    ui.put(
                        irect,
                        egui::Image::new(url.as_str())
                            .fit_to_exact_size(irect.size())
                            .corner_radius(egui::CornerRadius::same(11)),
                    );
                }
                // escurece com a distância do centro
                let dark = (ar * 55.0).min(170.0) as u8;
                ui.painter()
                    .rect_filled(r, cr, egui::Color32::from_black_alpha(dark));

                // detalhes só na carta da frente (fade com frontness)
                if is_front && fa > 0.02 {
                    // véu em gradiente no rodapé da carta
                    let strip = egui::Rect::from_min_max(
                        egui::pos2(r.min.x + cw * 0.03, r.max.y - ch * 0.17),
                        egui::pos2(r.max.x - cw * 0.03, r.max.y - ch * 0.022),
                    );
                    ui.painter().rect_filled(
                        strip,
                        egui::CornerRadius::same(10),
                        egui::Color32::from_black_alpha((208.0 * fa) as u8),
                    );
                    ui.painter().rect_stroke(
                        strip,
                        egui::CornerRadius::same(10),
                        egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_white_alpha((34.0 * fa) as u8),
                        ),
                        egui::StrokeKind::Inside,
                    );
                    let tg = ui.painter().layout_no_wrap(
                        m.title.clone(),
                        egui::FontId::proportional(13.5),
                        egui::Color32::WHITE,
                    );
                    let tpos = egui::pos2(
                        strip.min.x + 9.0,
                        strip.center().y - tg.size().y / 2.0,
                    );
                    ui.painter()
                        .with_clip_rect(strip)
                        .galley(tpos, tg, egui::Color32::WHITE);
                    // tag DESTAQUE com gradiente accent e estrela
                    let tag_txt = "★ DESTAQUE";
                    let tg_tag = ui.painter().layout_no_wrap(
                        tag_txt.to_string(),
                        egui::FontId::proportional(10.5),
                        egui::Color32::WHITE,
                    );
                    let tag_w = (tg_tag.size().x + 18.0).min(cw * 0.52);
                    let tag_rect = egui::Rect::from_min_size(
                        r.min + egui::vec2(cw * 0.05, ch * 0.035),
                        egui::vec2(tag_w, 21.0),
                    );
                    ui.painter().rect_filled(
                        tag_rect,
                        egui::CornerRadius::same(7),
                        egui::Color32::from_rgba_unmultiplied(
                            229,
                            9,
                            20,
                            (255.0 * fa) as u8,
                        ),
                    );
                    ui.painter().rect_stroke(
                        tag_rect,
                        egui::CornerRadius::same(7),
                        egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_rgba_unmultiplied(
                                255,
                                255,
                                255,
                                (70.0 * fa) as u8,
                            ),
                        ),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().galley(
                        egui::pos2(
                            tag_rect.center().x - tg_tag.size().x * 0.5,
                            tag_rect.center().y - tg_tag.size().y * 0.5 + 0.5,
                        ),
                        tg_tag,
                        egui::Color32::from_rgba_unmultiplied(
                            255,
                            255,
                            255,
                            (255.0 * fa) as u8,
                        ),
                    );
                    // glow + borda accent
                    ui.painter().rect_stroke(
                        r.expand(3.0),
                        egui::CornerRadius::same(17),
                        egui::Stroke::new(
                            2.4_f32,
                            egui::Color32::from_rgba_unmultiplied(
                                255,
                                46,
                                60,
                                (46.0 * fa) as u8,
                            ),
                        ),
                        egui::StrokeKind::Outside,
                    );
                    ui.painter().rect_stroke(
                        r,
                        cr,
                        egui::Stroke::new(
                            2.0_f32,
                            egui::Color32::from_rgba_unmultiplied(
                                255,
                                72,
                                84,
                                (225.0 * fa) as u8,
                            ),
                        ),
                        egui::StrokeKind::Inside,
                    );
                } else {
                    ui.painter().rect_stroke(
                        r,
                        cr,
                        egui::Stroke::new(
                            1.0_f32,
                            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                        ),
                        egui::StrokeKind::Inside,
                    );
                }
            }

            // ---- painel de descrição: encolhe na direção da saída ----
            // zera exatamente no ponto de troca (|rel| = 0.5) → o texto
            // some antes do card mudar e o novo cresce do lado oposto
            let p = ((0.5 - front_rel.abs()) / 0.4).clamp(0.0, 1.0);
            if p > 0.02 {
                let fa_sc = 1.0 - front_rel.abs().min(2.0) * 0.085;
                let cw_f = 195.0_f32 * fa_sc;
                let card_cx = cx + front_rel * slot;
                // base: à direita da carta; desloca p/ o lado da saída e estreita
                let base_x = card_cx + cw_f / 2.0 + 14.0;
                let px = base_x + front_rel.signum() * (1.0 - p) * 80.0;
                let pw = 345.0_f32 * (0.55 + 0.45 * p);
                let ph = 280.0_f32;
                let prect = egui::Rect::from_min_size(
                    egui::pos2(px, cy - ph / 2.0),
                    egui::vec2(pw, ph),
                );
                let pa = (70.0 + 165.0 * p) as u8;
                // sombra projetada + halo suave na cor do filme
                ui.painter().rect_filled(
                    prect.translate(egui::vec2(0.0, 8.0)).expand(4.0),
                    egui::CornerRadius::same(18),
                    egui::Color32::from_black_alpha((70.0 * p) as u8),
                );
                paint_radial_glow(
                    ui.painter(),
                    prect.center(),
                    pw * 0.62,
                    ph * 0.58,
                    front_acc,
                    (26.0 * p) as u8,
                );
                // vidro escuro em gradiente vertical
                let pr = egui::CornerRadius::same(16);
                paint_vertical_gradient(
                    ui.painter(),
                    prect,
                    egui::Color32::from_rgba_unmultiplied(28, 30, 48, pa),
                    egui::Color32::from_rgba_unmultiplied(12, 13, 22, pa),
                );
                ui.painter().rect_stroke(
                    prect,
                    pr,
                    egui::Stroke::new(
                        1.2_f32,
                        egui::Color32::from_rgba_unmultiplied(
                            255,
                            255,
                            255,
                            (46.0 * p) as u8,
                        ),
                    ),
                    egui::StrokeKind::Inside,
                );
                // fio de luz superior
                ui.painter().line_segment(
                    [
                        egui::pos2(prect.min.x + 14.0, prect.min.y + 1.0),
                        egui::pos2(prect.max.x - 14.0, prect.min.y + 1.0),
                    ],
                    egui::Stroke::new(
                        1.0_f32,
                        egui::Color32::from_white_alpha((70.0 * p) as u8),
                    ),
                );
                // liseré accent à esquerda do painel
                paint_radial_glow(
                    ui.painter(),
                    egui::pos2(prect.min.x + 1.0, prect.center().y),
                    9.0,
                    ph * 0.38,
                    front_acc,
                    (90.0 * p) as u8,
                );
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(prect.min.x, prect.min.y + 12.0),
                        egui::vec2(3.0, ph - 24.0),
                    ),
                    egui::CornerRadius::same(2),
                    egui::Color32::from_rgba_unmultiplied(
                        front_acc.r(),
                        front_acc.g(),
                        front_acc.b(),
                        (220.0 * p) as u8,
                    ),
                );
                let builder = egui::UiBuilder::new().max_rect(prect);
                ui.allocate_new_ui(builder, |ui2| {
                    ui2.set_clip_rect(prect);
                    ui2.vertical(|ui| {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.add_space(14.0);
                            ui.vertical(|ui| {
                                ui.set_max_width(pw - 28.0);
                                ui.label(
                                    egui::RichText::new(&fm.title)
                                        .size(17.0)
                                        .strong()
                                        .color(egui::Color32::WHITE),
                                );
                                if let Some(o) = &fm.title_orig {
                                    ui.label(
                                        egui::RichText::new(o)
                                            .italics()
                                            .size(11.5)
                                            .color(egui::Color32::from_gray(140)),
                                    );
                                }
                                ui.horizontal_wrapped(|ui| {
                                    if let Some(y) = fm.year {
                                        ui.label(
                                            egui::RichText::new(format!("{y}"))
                                                .size(11.5)
                                                .color(egui::Color32::from_gray(215)),
                                        );
                                        ui.label(
                                            egui::RichText::new("•")
                                                .size(11.5)
                                                .color(egui::Color32::from_gray(90)),
                                        );
                                    }
                                    if let Some(r) = fm.imdb {
                                        let c = if r >= 7.0 {
                                            egui::Color32::from_rgb(240, 180, 40)
                                        } else {
                                            egui::Color32::from_gray(215)
                                        };
                                        ui.label(
                                            egui::RichText::new(format!("IMDb {r:.1}"))
                                                .size(11.5)
                                                .color(c)
                                                .strong(),
                                        );
                                        ui.label(
                                            egui::RichText::new("•")
                                                .size(11.5)
                                                .color(egui::Color32::from_gray(90)),
                                        );
                                    }
                                    let fg_disp = display_genres(&fm);
                                    if !fg_disp.is_empty() {
                                        ui.label(
                                            egui::RichText::new(fg_disp.join(", "))
                                                .size(11.5)
                                                .color(egui::Color32::from_gray(180)),
                                        );
                                    }
                                });
                                ui.horizontal_wrapped(|ui| {
                                    for q in fm.qualities.iter().take(3) {
                                        badge(ui, q, egui::Color32::from_rgb(50, 50, 62));
                                    }
                                    badge_colored(
                                        ui,
                                        fm.audio.label(),
                                        Self::audio_badge_color(fm.audio),
                                    );
                                });
                                ui.add_space(4.0);
                                if let Some(s) = &fm.synopsis {
                                    let short: String = s.chars().take(200).collect();
                                    ui.label(
                                        egui::RichText::new(format!("{short}…"))
                                            .size(11.5)
                                            .color(egui::Color32::from_gray(190)),
                                    );
                                }
                                ui.add_space(8.0);
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.horizontal(|ui| {
                                    if mini_action_button(ui, "Ver detalhes", false) {
                                        detail_idx = Some(front_j);
                                    }
                                    if fm.magnet.is_some()
                                        && mini_action_button(ui, "⬇ Baixar", true)
                                    {
                                        dl_idx = Some(front_j);
                                    }
                                });
                            });
                        });
                    });
                });
            }
        });

        // linha do timer: trilha escura + preenchimento vermelho com glow
        let prog = (self.hero_dt / FAN_PERIOD).clamp(0.0, 1.0);
        let bar_y = fan_rect.max.y - 9.0;
        let track = egui::Rect::from_min_size(
            egui::pos2(fan_rect.min.x + 10.0, bar_y),
            egui::vec2(fan_rect.width() - 20.0, 4.0),
        );
        ui.painter().rect_filled(
            track,
            egui::CornerRadius::same(2),
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 22),
        );
        if prog > 0.0 {
            let fill = egui::Rect::from_min_size(
                track.min,
                egui::vec2(track.width() * prog, 4.0),
            );
            paint_radial_glow(
                ui.painter(),
                fill.center(),
                fill.width() * 0.55 + 18.0,
                9.0,
                ACCENT_SOFT,
                48,
            );
            ui.painter().rect_filled(
                fill,
                egui::CornerRadius::same(2),
                ACCENT,
            );
            // ponta luminosa do timer
            let tip = egui::pos2(fill.max.x, fill.center().y);
            paint_radial_glow(ui.painter(), tip, 14.0, 9.0, ACCENT_SOFT, 120);
            ui.painter().circle_filled(
                tip,
                2.6,
                egui::Color32::from_rgb(255, 214, 218),
            );
        }

        // cursor normal sobre a roleta — sem ícone de garra/cruz.
        // no fim da função: última escrita do frame vence
        if self.fan_dragging || fan_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
        }

        // clique: hit-test nas cartas desenhadas (o painel fica por cima)
        if fan_resp.clicked() {
            if let Some(pos) = fan_resp.interact_pointer_pos() {
                for &(j, r) in hits.iter().rev() {
                    if r.contains(pos) {
                        detail_idx = Some(j);
                        break;
                    }
                }
            }
        }

        // ações após o desenho (evita conflito de borrow)
        if let Some(i) = detail_idx {
            self.go_page(Page::Detail(pool[i].clone()), AnimMode::Push, None);
        }
        if let Some(i) = dl_idx {
            self.start_download(&pool[i]);
        }
    }

    /// banner de destaque no topo do Início (estilo streaming)
    #[allow(dead_code)]
    fn hero_banner(&mut self, ui: &mut egui::Ui, m: &Movie) {
        let avail = ui.available_width();
        let height = 240.0_f32;
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(avail, height),
            egui::Sense::hover(),
        );
        let hov = ui
            .ctx()
            .animate_bool(response.id.with("hero_hov"), response.hovered());
        let r = egui::CornerRadius::same(12);

        // fundo com leve clareamento no hover
        let bg = lerp_color(
            egui::Color32::from_rgb(17, 17, 25),
            egui::Color32::from_rgb(30, 30, 44),
            hov,
        );
        ui.painter().rect_filled(rect, r, bg);
        // barra accent na borda esquerda
        ui.painter().rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(4.0, height)),
            egui::CornerRadius::same(2),
            ACCENT,
        );
        // borda sutil que clareia no hover
        let ba = (20.0 + 50.0 * hov) as u8;
        ui.painter().rect_stroke(
            rect,
            r,
            egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, ba),
            ),
            egui::StrokeKind::Inside,
        );

        // ---- poster à direita ----
        let mut poster_rect = egui::Rect::NOTHING;
        let poster_res = self.poster_resolver(ui.ctx());
        if let Some(p) = poster_res.resolve(m) {
            let ph = height - 26.0;
            let pw = ph * 0.667;
            poster_rect = egui::Rect::from_min_size(
                egui::pos2(rect.max.x - pw - 18.0, rect.center().y - ph / 2.0),
                egui::vec2(pw, ph),
            );
            let hero_img = p.replace("/w500/", "/w342/");
            ui.put(
                poster_rect,
                egui::Image::new(hero_img.as_str())
                    .fit_to_exact_size(poster_rect.size())
                    .corner_radius(egui::CornerRadius::same(8)),
            );
        }

        // ---- textos à esquerda ----
        let tx = rect.min.x + 22.0;
        let avail_text = if poster_rect == egui::Rect::NOTHING {
            avail - 44.0
        } else {
            poster_rect.min.x - tx - 24.0
        };
        let painter = ui.painter().clone();
        let mut y = rect.min.y + 16.0;

        // etiqueta "EM DESTAQUE"
        let lab = painter.layout_no_wrap(
            "✦  EM DESTAQUE".to_string(),
            egui::FontId::proportional(11.0),
            ACCENT,
        );
        painter.galley(egui::pos2(tx, y), lab, ACCENT);
        y += 20.0;

        // título (quebra linha se necessário)
        let title_col = egui::Color32::WHITE;
        let tg = painter.layout(
            m.title.clone(),
            egui::FontId::proportional(23.0),
            title_col,
            avail_text,
        );
        painter.galley(egui::pos2(tx, y), tg.clone(), title_col);
        y += tg.size().y + 4.0;

        // meta: ano • imdb • gêneros • áudio
        let mut meta: Vec<String> = Vec::new();
        if let Some(yr) = m.year {
            meta.push(yr.to_string());
        }
        if let Some(r) = m.imdb {
            meta.push(format!("IMDb {r:.1}"));
        }
        let mg_disp = display_genres(m);
        if !mg_disp.is_empty() {
            meta.push(mg_disp.join(", "));
        }
        meta.push(m.audio.label().to_string());
        if m.official_dub {
            meta.push("Dublado Oficial".into());
        }
        if !meta.is_empty() {
            let mc = egui::Color32::from_gray(190);
            let mg = painter.layout(
                meta.join("   •   "),
                egui::FontId::proportional(12.5),
                mc,
                avail_text,
            );
            painter.galley(egui::pos2(tx, y), mg, mc);
            y += 18.0;
        }

        // sinopse (até ~3 linhas)
        if let Some(syn) = &m.synopsis {
            let sc = egui::Color32::from_gray(160);
            let sg = painter.layout(
                truncate(syn, 320),
                egui::FontId::proportional(12.5),
                sc,
                avail_text,
            );
            painter.galley(egui::pos2(tx, y), sg, sc);
        }

        // ---- botões ----
        let btn_y = rect.max.y - 36.0;
        let btn_h = 30.0;
        let mut clicked_detail = false;
        let mut clicked_dl = false;
        ui.allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_size(
                    egui::pos2(tx, btn_y),
                    egui::vec2(avail_text, btn_h),
                ))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.horizontal(|ui| {
                    // botão accent "Ver detalhes"
                    ui.style_mut().visuals.widgets.inactive.bg_fill = ACCENT;
                    ui.style_mut().visuals.widgets.hovered.bg_fill =
                        egui::Color32::from_rgb(255, 45, 60);
                    ui.style_mut().visuals.widgets.active.bg_fill =
                        egui::Color32::from_rgb(200, 5, 18);
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Ver detalhes")
                                    .color(egui::Color32::WHITE)
                                    .strong(),
                            )
                            .min_size(egui::vec2(0.0, btn_h)),
                        )
                        .clicked()
                    {
                        clicked_detail = true;
                    }
                    if m.magnet.is_some() {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("⬇ Baixar")
                                        .color(egui::Color32::WHITE),
                                )
                                .min_size(egui::vec2(0.0, btn_h)),
                            )
                            .clicked()
                        {
                            clicked_dl = true;
                        }
                    }
                });
            },
        );
        if clicked_detail {
            self.go_page(Page::Detail(m.clone()), AnimMode::Push, None);
        }
        if clicked_dl {
            self.start_download(m);
        }

        // clique no poster também abre detalhes
        if poster_rect != egui::Rect::NOTHING {
            let pr = ui.interact(
                poster_rect,
                response.id.with("hero_poster"),
                egui::Sense::click(),
            );
            let pr_clicked = pr.clicked();
            let pr_center = poster_rect.center();
            let _ = pr_center;
            pr.on_hover_cursor(egui::CursorIcon::PointingHand);
            if pr_clicked {
                self.go_page(Page::Detail(m.clone()), AnimMode::Push, Some(poster_rect));
            }
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 7.0;
            ui.add_space(2.0);
            filter_header("Tipo")
                .show(ui, |ui| {
                    let (ab, af) = chip_colors(egui::Color32::from_rgb(229, 9, 20));
                    ui.horizontal_wrapped(|ui| {
                        for (i, label) in [(0u8, "Todos"), (1, "Filmes"), (2, "Séries")] {
                            if filter_chip(
                                ui,
                                label,
                                self.pending_filters.media_type == i,
                                ab,
                                af,
                            ) {
                                self.pending_filters.media_type = i;
                            }
                            ui.add_space(6.0);
                        }
                    });
                });

            filter_header("Gênero")
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for g in KNOWN_GENRES {
                            let gkey = normalize_genre(g);
                            let sel = self
                                .pending_filters
                                .genres
                                .iter()
                                .any(|x| normalize_genre(x) == gkey);
                            // chip selecionado usa as cores do gênero
                            let (gb, gf) = genre_style(&gkey);
                            if filter_chip(ui, g, sel, gb, gf) {
                                if sel {
                                    self.pending_filters
                                        .genres
                                        .retain(|x| normalize_genre(x) != gkey);
                                } else {
                                    self.pending_filters.genres.push(g.to_string());
                                }
                            }
                            ui.add_space(6.0);
                        }
                    });
                });

            filter_header("Ano de lançamento")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("de");
                        let mut min = self.pending_filters.year_min.unwrap_or(1900) as i32;
                        if ui
                            .add(egui::DragValue::new(&mut min).range(1900..=2026).speed(1))
                            .changed()
                        {
                            self.pending_filters.year_min = Some(min as u16);
                        }
                        ui.label("até");
                        let mut max = self.pending_filters.year_max.unwrap_or(2026) as i32;
                        if ui
                            .add(egui::DragValue::new(&mut max).range(1900..=2026).speed(1))
                            .changed()
                        {
                            self.pending_filters.year_max = Some(max as u16);
                        }
                    });
                    if ui.button("Limpar ano").clicked() {
                        self.pending_filters.year_min = None;
                        self.pending_filters.year_max = None;
                    }
                });

            filter_header("Nota IMDb mínima")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut v = self.pending_filters.imdb_min;
                        if ui
                            .add(egui::Slider::new(&mut v, 0.0..=10.0).step_by(0.5))
                            .changed()
                        {
                            self.pending_filters.imdb_min = v;
                        }
                        ui.label(format!("{:.1}", self.pending_filters.imdb_min));
                    });
                });

            filter_header("Qualidade")
                .show(ui, |ui| {
                    const QS: &[&str] = &[
                        "1080p", "720p", "4K", "480p", "CAMRip", "WEB-DL", "WEBRip", "BluRay",
                        "HDTS", "HDTv", "BRRip", "BDRip", "DVDRip", "DVDScr", "HDCAM", "3D",
                    ];
                    ui.horizontal_wrapped(|ui| {
                        let (qb, qf) =
                            chip_colors(egui::Color32::from_rgb(120, 170, 255));
                        for q in QS {
                            let sel = self
                                .pending_filters
                                .qualities
                                .iter()
                                .any(|x| norm(x) == norm(q));
                            if filter_chip(ui, q, sel, qb, qf) {
                                if sel {
                                    self.pending_filters
                                        .qualities
                                        .retain(|x| norm(x) != norm(q));
                                } else {
                                    self.pending_filters.qualities.push(q.to_string());
                                }
                            }
                            ui.add_space(6.0);
                        }
                    });
                });

            filter_header("Áudio")
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for a in
                            [AudioType::Dublado, AudioType::Dual, AudioType::Legendado]
                        {
                            let sel = self.pending_filters.audio.contains(&a);
                            let (ab, af) =
                                chip_colors(Self::audio_badge_color(a));
                            let label = format!(
                                "{} ({})",
                                a.label(),
                                count_audio(&self.catalog, a)
                            );
                            if filter_chip(ui, &label, sel, ab, af) {
                                if sel {
                                    self.pending_filters.audio.retain(|x| *x != a);
                                } else {
                                    self.pending_filters.audio.push(a);
                                }
                            }
                            ui.add_space(6.0);
                        }
                    });
                });

            filter_header("Ordenar")
                .show(ui, |ui| {
                    let (sb, sf) =
                        chip_colors(egui::Color32::from_rgb(200, 205, 220));
                    ui.horizontal_wrapped(|ui| {
                        for (mode, label) in [
                            (SortMode::Recentes, "Recentes"),
                            (SortMode::Nota, "Nota IMDb"),
                            (SortMode::Ano, "Ano"),
                            (SortMode::Titulo, "Título"),
                        ] {
                            if filter_chip(
                                ui,
                                label,
                                self.pending_filters.sort == mode,
                                sb,
                                sf,
                            ) {
                                self.pending_filters.sort = mode;
                            }
                            ui.add_space(6.0);
                        }
                    });
                });

            // Botão primário estilo streaming (pill vermelho)
            ui.add_space(10.0);
            if accent_pill(ui, "APLICAR FILTROS").clicked() {
                // filtros são 100% client-side — aplica na hora; o sync do
                // catálogo com o site roda em background (cache dinâmico)
                self.filters = self.pending_filters.clone();
                // registra a busca no histórico (base da recomendação da Home)
                let q = self.filters.search.trim().to_string();
                if !q.is_empty() {
                    let n = norm(&q);
                    self.recent_searches.retain(|x| norm(x) != n);
                    self.recent_searches.insert(0, q);
                    self.recent_searches.truncate(10);
                    // frequência real da busca — pesa a recomendação
                    *self.search_counts.entry(n).or_default() += 1;
                    if self.search_counts.len() > 300 {
                        self.search_counts.retain(|_, c| *c > 1);
                    }
                    self.profile_rev += 1;
                    self.prefs_dirty = true;
                }
                self.maybe_sync_catalog();
                self.toast = Some(("Filtros aplicados".into(), Instant::now()));
            }

            ui.horizontal(|ui| {
                if ghost_pill(ui, "Limpar filtros").clicked() {
                    self.pending_filters = Filters::default();
                    self.filters = Filters::default();
                    self.toast = Some(("Filtros limpos".into(), Instant::now()));
                }
            });

            ui.add_space(8.0);
            if ghost_pill(ui, "↻ Atualizar catálogo").clicked() {
                self.refresh_catalog();
            }
        });
    }

    /// conteúdo da página atual (renderizado dentro do CentralPanel animado)
    fn page_body(&mut self, ui: &mut egui::Ui) {
        // luzes ambientes escuras: Home = tons da bandeira bi
        // (rosa/roxo/azul escurecidos); página de gênero = versão
        // escura da cor viva do tema daquele gênero
        let fx_elapsed = ui.input(|i| i.time) as f32;
        match &self.page {
            Page::Home => {
                // rosa #DC3988, roxo #7B2CBF, azul #0038A8 — versões
                // escuras + variantes mais claras pra ondas ricas
                const BI_LUX: [egui::Color32; 6] = [
                    egui::Color32::from_rgb(140, 40, 85),
                    egui::Color32::from_rgb(195, 75, 135),
                    egui::Color32::from_rgb(80, 42, 140),
                    egui::Color32::from_rgb(125, 75, 195),
                    egui::Color32::from_rgb(25, 60, 150),
                    egui::Color32::from_rgb(60, 110, 200),
                ];
                paint_ambient_fx(ui, &BI_LUX, fx_elapsed);
            }
            Page::Genre(key) => {
                let (_, vivid) = genre_style(key);
                // 5 tonalidades escuras da cor do gênero → 5 ondas
                let shades = [0.30f32, 0.45, 0.60, 0.75, 0.40];
                let lux: Vec<egui::Color32> = shades
                    .iter()
                    .map(|&f| {
                        egui::Color32::from_rgb(
                            (vivid.r() as f32 * f) as u8,
                            (vivid.g() as f32 * f) as u8,
                            (vivid.b() as f32 * f) as u8,
                        )
                    })
                    .collect();
                paint_ambient_fx(ui, &lux, fx_elapsed);
            }
            _ => {}
        }
        match self.page.clone() {
            Page::Detail(m) => {
                if tab_button(ui, Icon::Back, "Voltar", false).clicked() {
                    self.go_page(Page::Explore, AnimMode::Pop, None);
                }
                self.detail_page(ui, &m);
            }
            Page::Downloads | Page::Downloaded => {
                match self.page {
                    Page::Downloaded => {
                        page_heading(ui, "Títulos baixados");
                        self.downloaded_page(ui);
                    }
                    _ => {
                        page_heading(ui, "Downloads em andamento");
                        self.downloads_page(ui);
                    }
                }
            }
            Page::Genre(key) => {
                self.genre_page(ui, &key);
            }
            _ => {
                // isolamento de estado por página: push_id garante que cada página
                // tenha seu próprio espaço de IDs de widgets
                let page_id = match self.page {
                    Page::Home => "home",
                    Page::Explore => "explore",
                    Page::Favorites => "favorites",
                    _ => "other",
                };
                ui.push_id(page_id, |ui| {
                    // ordem dos itens (índices) conforme a página
                    let (items_storage, order): (Vec<Movie>, Vec<usize>) =
                        match self.page {
                            Page::Home | Page::Explore => {
                                let order = if matches!(self.page, Page::Home) {
                                    self.home_order()
                                } else {
                                    self.visible_order()
                                };
                                (Vec::new(), order)
                            }
                            Page::Favorites => {
                                let favs = self.favorites_movies();
                                let n = favs.len();
                                (favs, (0..n).collect())
                            }
                            _ => (Vec::new(), Vec::new()),
                        };
                    // itens efetivos: catálogo ou favoritos
                    let use_catalog = matches!(self.page, Page::Home | Page::Explore);
                    let empty_check = order.is_empty();

                    match self.page {
                        Page::Home => { page_heading(ui, "Lançamentos recentes"); }
                        Page::Explore => { page_heading(ui, "Explorar"); }
                        Page::Favorites => {
                            ui.horizontal(|ui| {
                                page_heading(ui, "Favoritos");
                                ui.add_space(12.0);
                                if ui.button("⬇ Exportar").clicked() {
                                    if let Some(path) =
                                        rfd_save_json("favoritos.json")
                                    {
                                        let json = serde_json::to_string_pretty(
                                            &self.favorites,
                                        )
                                        .unwrap_or_default();
                                        match std::fs::write(&path, json) {
                                            Ok(_) => {
                                                self.toast = Some((
                                                    format!(
                                                        "{} favoritos exportados",
                                                        self.favorites.len()
                                                    ),
                                                    Instant::now(),
                                                ));
                                            }
                                            Err(e) => {
                                                self.toast = Some((
                                                    format!(
                                                        "Erro ao exportar: {e}"
                                                    ),
                                                    Instant::now(),
                                                ));
                                            }
                                        }
                                    }
                                }
                                if ui.button("⬆ Importar").clicked() {
                                    if let Some(path) = rfd_open_json() {
                                        let parsed = std::fs::read_to_string(
                                            &path,
                                        )
                                        .ok()
                                        .and_then(|s| {
                                            serde_json::from_str::<
                                                HashMap<u64, Movie>,
                                            >(&s)
                                            .ok()
                                        });
                                        match parsed {
                                            Some(map) => {
                                                let n = map.len();
                                                self.favorites.extend(map);
                                                self.prefs_dirty = true;
                                                self.toast = Some((
                                                    format!(
                                                        "{n} favoritos importados"
                                                    ),
                                                    Instant::now(),
                                                ));
                                            }
                                            None => {
                                                self.toast = Some((
                                                    "Arquivo de favoritos inválido"
                                                        .into(),
                                                    Instant::now(),
                                                ));
                                            }
                                        }
                                    }
                                }
                            });
                        }
                        _ => {}
                    }
                    // roleta de cartas: frente = destaque, resto em leque atrás
                    if matches!(self.page, Page::Home) && !order.is_empty() {
                        // pool de destaques = primeiros 10 títulos
                        let feat = order.len().min(10);
                        let pool: Vec<Movie> = (0..feat)
                            .map(|i| self.catalog[order[i]].clone())
                            .collect();
                        ui.add_space(2.0);
                        self.card_fan(ui, &pool);
                        ui.add_space(12.0);
                    }
                    if !self.loading_done && self.catalog.is_empty() && use_catalog {
                        ui.centered_and_justified(|ui| {
                            ui.add(egui::Spinner::new().size(32.0));
                        });
                    } else if empty_check && self.loading_done {
                        ui.add_space(30.0);
                        if matches!(self.page, Page::Home) && self.catalog.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "Catálogo local vazio. Vá em Explorar e aplique filtros —\no app baixa os títulos do site em background e eles ficam salvos aqui.",
                                )
                                .italics()
                                .color(egui::Color32::GRAY),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("Nenhum título encontrado com esses filtros.")
                                    .italics()
                                    .color(egui::Color32::GRAY),
                            );
                        }
                    } else if matches!(self.page, Page::Home) {
                        // Home: fileiras por gênero — scroll próprio abaixo da roleta
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                egui::RichText::new("Tipo:")
                                    .size(13.5)
                                    .color(egui::Color32::from_rgb(176, 182, 206)),
                            );
                            if ui
                                .selectable_label(self.media_tab == 1, "Filmes")
                                .clicked()
                            {
                                self.media_tab = 1;
                            }
                            if ui
                                .selectable_label(self.media_tab == 2, "Séries")
                                .clicked()
                            {
                                self.media_tab = 2;
                            }
                            ui.add_space(14.0);
                            ui.label(
                                egui::RichText::new("Filtro:")
                                    .size(13.5)
                                    .color(egui::Color32::from_rgb(176, 182, 206)),
                            );
                            for (chip, label) in [
                                (0u8, "Todos"),
                                (1, "2020+"),
                                (2, "★8+"),
                            ] {
                                if ui
                                    .selectable_label(self.home_chip == chip, label)
                                    .clicked()
                                    && self.home_chip != chip
                                {
                                    self.home_chip = chip;
                                    // força rebuild das fileiras já
                                    // (key não cobre o chip)
                                    self.home_rows_key.clear();
                                    self.home_rows_at =
                                        Instant::now() - Duration::from_secs(10);
                                }
                            }
                        });
                        ui.add_space(4.0);
                        self.build_home_rows();
                        self.draw_rows(ui, false);
                    } else {
                        // id_salt estável por página+filtros: NÃO incluir
                        // catalog_version, senão o scroll reseta a cada página baixada
                        let id_salt = format!(
                            "{}_{}",
                            match self.page {
                                Page::Home => "home",
                                Page::Explore => "explore",
                                Page::Favorites => "favorites",
                                _ => "other",
                            },
                            query_key(&self.filters)
                        );
                        let hl = search_terms(&self.filters.search);
                        let pres = self.poster_resolver(ui.ctx());
                        let clicked = if use_catalog {
                            Self::draw_grid(ui, &self.catalog, &order, &id_salt, &hl, &pres)
                        } else {
                            Self::draw_grid(ui, &items_storage, &order, &id_salt, &hl, &pres)
                        };
                        if let Some((i, rect)) = clicked {
                            let m = if use_catalog {
                                self.catalog[i].clone()
                            } else {
                                items_storage[i].clone()
                            };
                            self.go_page(
                                Page::Detail(m),
                                AnimMode::Push,
                                Some(rect),
                            );
                        }
                    }
                });
            }
        }
    }

    fn detail_page(&mut self, ui: &mut egui::Ui, m: &Movie) {
        let poster_res = self.poster_resolver(ui.ctx());
        // gradiente radial de fundo com as cores dos gêneros do título
        paint_detail_gradient(ui, m);
        // ondas de luz ambientes animadas — mesmas da Home/página de
        // gênero, tingidas pelas cores dos gêneros do título
        {
            let t = ui.input(|i| i.time) as f32;
            let mut cols: Vec<egui::Color32> = Vec::new();
            for (i, key) in effective_genres(m).iter().take(5).enumerate() {
                let (_, vivid) = genre_style(key);
                // escurece em tonalidades alternadas — ambiente, não
                // berrante (mesmo esquema das 5 ondas da página de gênero)
                let f = [0.42f32, 0.58, 0.36, 0.66, 0.48][i % 5];
                cols.push(egui::Color32::from_rgb(
                    (vivid.r() as f32 * f) as u8,
                    (vivid.g() as f32 * f) as u8,
                    (vivid.b() as f32 * f) as u8,
                ));
            }
            if cols.is_empty() {
                cols.push(egui::Color32::from_rgb(96, 54, 140));
            }
            paint_ambient_fx(ui, &cols, t);
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            // ============ topo: capa + bloco de informações ============
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                // poster grande — zoom sutil no hover
                if let Some(p) = poster_res.resolve(m) {
                    let big = p.replace("/w500/", "/w342/");
                    let size = egui::vec2(190.0, 285.0);
                    let (pr, presp) = ui.allocate_exact_size(
                        size,
                        egui::Sense::click(),
                    );
                    let hov = ui.ctx().animate_bool(
                        presp.id.with("poster_hov"),
                        presp.hovered(),
                    );
                    let zoom = 1.0 + 0.04 * hov;
                    let pr2 = egui::Rect::from_center_size(
                        pr.center(),
                        size * zoom,
                    );
                    egui::Image::new(big.as_str())
                        .fit_to_exact_size(pr2.size())
                        .corner_radius(egui::CornerRadius::same(10))
                        .paint_at(ui, pr2);
                    if hov > 0.02 {
                        ui.painter().rect_stroke(
                            pr2,
                            egui::CornerRadius::same(10),
                            egui::Stroke::new(
                                1.5_f32,
                                egui::Color32::from_rgba_unmultiplied(
                                    255, 255, 255, (200.0 * hov) as u8,
                                ),
                            ),
                            egui::StrokeKind::Outside,
                        );
                    }
                    presp.on_hover_cursor(egui::CursorIcon::PointingHand);
                } else {
                    ui.allocate_space(egui::vec2(190.0, 285.0));
                }
                ui.add_space(18.0);
                ui.vertical(|ui| {
                    ui.set_max_width(ui.available_width());
                    // nome — cor = mistura dos gêneros principais do título
                    let accent = movie_accent(m);
                    ui.label(
                        egui::RichText::new(&m.title)
                            .size(24.0)
                            .strong()
                            .color(accent),
                    );
                    if let Some(o) = &m.title_orig {
                        ui.label(
                            egui::RichText::new(o)
                                .italics()
                                .size(13.0)
                                .color(egui::Color32::from_gray(150)),
                        );
                    }
                    ui.add_space(6.0);
                    // linha de meta: ano • nota • gêneros
                    ui.horizontal_wrapped(|ui| {
                        if let Some(y) = m.year {
                            ui.label(
                                egui::RichText::new(format!("{y}"))
                                    .color(egui::Color32::from_gray(210)),
                            );
                            ui.label(egui::RichText::new("•").color(egui::Color32::from_gray(90)));
                        }
                        if let Some(r) = m.imdb {
                            let c = if r >= 7.0 {
                                egui::Color32::from_rgb(240, 180, 40)
                            } else {
                                egui::Color32::from_gray(210)
                            };
                            ui.label(
                                egui::RichText::new(format!("IMDb {r:.1}"))
                                    .color(c)
                                    .strong(),
                            );
                            ui.label(egui::RichText::new("•").color(egui::Color32::from_gray(90)));
                        }
                        // gêneros como badges coloridos (cor do gênero)
                        let detail_genres = display_genres(m);
                        for (i, g) in detail_genres.iter().take(4).enumerate() {
                            if i > 0 {
                                ui.label(
                                    egui::RichText::new("•")
                                        .color(egui::Color32::from_gray(90)),
                                );
                            }
                            let (_, fg) = genre_style(&normalize_genre(g));
                            badge_colored(ui, g, fg);
                        }
                    });
                    ui.add_space(8.0);
                    // badges: qualidades + áudio + flags
                    ui.horizontal_wrapped(|ui| {
                        for q in &m.qualities {
                            badge(ui, q, egui::Color32::from_rgb(50, 50, 60));
                        }
                        badge_colored(ui, m.audio.label(), Self::audio_badge_color(m.audio));
                        if m.official_dub {
                            badge_colored(ui, "Dublado Oficial", egui::Color32::from_rgb(30, 130, 70));
                        }
                        if m.is_series {
                            badge_colored(ui, "Série", egui::Color32::from_rgb(140, 60, 180));
                        }
                    });
                    // ficha técnica compacta dentro do mesmo bloco
                    ui.add_space(6.0);
                    let mut spec_bits: Vec<String> = Vec::new();
                    if let Some(f) = &m.format { spec_bits.push(f.clone()); }
                    if let Some(l) = &m.language { spec_bits.push(l.clone()); }
                    if let Some(d) = &m.duration { spec_bits.push(d.clone()); }
                    if let Some(sz) = &m.size { spec_bits.push(sz.clone()); }
                    if !spec_bits.is_empty() {
                        ui.label(
                            egui::RichText::new(spec_bits.join("  •  "))
                                .size(12.0)
                                .color(egui::Color32::from_gray(130)),
                        );
                    }
                    if let Some(o) = &m.title_orig {
                        let _ = o;
                    }

                    // ações (download fica nos botões de versão abaixo)
                    ui.add_space(12.0);
                    ui.horizontal_wrapped(|ui| {
                        if let Some(w) = &m.watch_online {
                            if ui
                                .button(egui::RichText::new("▶ Assistir Online").strong())
                                .clicked()
                            {
                                let _ = open::that(w);
                            }
                        }
                        let q = format!("{} {} trailer", m.title, m.year.map(|y| y.to_string()).unwrap_or_default());
                        if ui.button("🎬 Trailer").clicked() {
                            let _ = open::that(&format!(
                                "https://www.youtube.com/results?search_query={}",
                                urlenc(&q)
                            ));
                        }
                        let fav = self.favorites.contains_key(&m.id);
                        if ui
                            .button(if fav { "★ Favorito" } else { "☆ Favoritar" })
                            .clicked()
                        {
                            self.toggle_fav(m);
                        }
                        let in_wl = self.watchlist.contains(&m.id);
                        if ui
                            .button(if in_wl {
                                "✓ Assistir depois"
                            } else {
                                "▶ Assistir depois"
                            })
                            .clicked()
                        {
                            if in_wl {
                                self.watchlist.retain(|&x| x != m.id);
                                self.toast = Some((
                                    "Removido da fila".into(),
                                    Instant::now(),
                                ));
                            } else {
                                self.watchlist.push(m.id);
                                self.toast = Some((
                                    "Adicionado pra assistir depois".into(),
                                    Instant::now(),
                                ));
                            }
                            self.watchlist_rev += 1;
                            self.prefs_dirty = true;
                        }
                    });

                    // sinopse — logo abaixo da última linha de
                    // descrição do título, dentro da coluna de info
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.set_max_width(ui.available_width());
                            ui.label(
                                egui::RichText::new("Sinopse")
                                    .size(16.0)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            );
                            ui.add_space(4.0);
                            if let Some(s) = &m.synopsis {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(s)
                                            .size(20.0)
                                            .color(egui::Color32::from_gray(205)),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Wrap),
                                );
                            } else {
                                ui.label(
                                    egui::RichText::new("Sinopse não disponível.")
                                        .italics()
                                        .color(egui::Color32::GRAY),
                                );
                            }
                        });
                    });
                });
            });

            ui.add_space(14.0);

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Publicado em").weak());
                ui.label(&m.date[..10.min(m.date.len())]);
                ui.hyperlink_to("Ver no comando1.com", &m.link);
            });

            // ============ elenco ============
            // fetch 1x por título em thread (cache persistente no tmdb.rs)
            let cast = crate::tmdb::cast_cached(m);
            if cast.is_none() && self.cast_asked.insert(m.id) {
                let m2 = m.clone();
                let ctx2 = ui.ctx().clone();
                std::thread::spawn(move || {
                    let _ = crate::tmdb::fetch_cast(&m2);
                    ctx2.request_repaint();
                });
            }
            if let Some(cast) = cast.filter(|c| !c.is_empty()) {
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new("Elenco")
                        .size(16.0)
                        .strong()
                        .color(egui::Color32::WHITE),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for c in cast.iter().take(10) {
                        ui.vertical(|ui| {
                            let (pr, resp) = ui.allocate_exact_size(
                                egui::vec2(54.0, 54.0),
                                egui::Sense::hover(),
                            );
                            // tooltip: nome + personagem ao passar o mouse
                            let tip = if c.character.is_empty() {
                                c.name.clone()
                            } else {
                                format!("{}\ncomo {}", c.name, c.character)
                            };
                            resp.on_hover_text(tip);
                            if let Some(pp) = &c.profile_path {
                                let url =
                                    format!("https://image.tmdb.org/t/p/w185{pp}");
                                ui.put(
                                    pr,
                                    egui::Image::new(url.as_str())
                                        .fit_to_exact_size(egui::vec2(54.0, 54.0))
                                        .corner_radius(egui::CornerRadius::same(27)),
                                );
                            } else {
                                ui.painter().rect_filled(
                                    pr,
                                    egui::CornerRadius::same(27),
                                    egui::Color32::from_rgb(35, 35, 40),
                                );
                                let ini = c
                                    .name
                                    .chars()
                                    .next()
                                    .unwrap_or('?')
                                    .to_uppercase()
                                    .to_string();
                                let g = ui.painter().layout_no_wrap(
                                    ini,
                                    egui::FontId::proportional(18.0),
                                    egui::Color32::GRAY,
                                );
                                let pos = pr.center()
                                    - g.size() * 0.5
                                    - egui::vec2(0.0, 1.0);
                                ui.painter().galley(pos, g, egui::Color32::WHITE);
                            }
                            ui.label(
                                egui::RichText::new(truncate(&c.name, 14))
                                    .size(10.5)
                                    .color(egui::Color32::from_gray(180)),
                            );
                        });
                        ui.add_space(10.0);
                    }
                });
            }

            // ============ versões disponíveis ==========
            // coluna centralizada com largura máxima
            let avail = ui.available_width();
            let col_w = (avail - 140.0).min(760.0).max(300.0);
            let margin = ((avail - col_w) / 2.0).max(0.0);

            if m.is_series {
                // séries: cada temporada é um post separado no site —
                // agrupa por nome-base + nº da temporada; cada temporada
                // mostra seus botões de download (dublado/dual/legendado)
                let (base, _) = self.series_key_of(&m.title);
                let mut pool: Vec<Movie> = vec![m.clone()];
                pool.extend(
                    self.catalog
                        .iter()
                        .filter(|o| {
                            o.id != m.id
                                && o.is_series
                                && self.series_key_of(&o.title).0 == base
                                && (o.year == m.year
                                    || o.year.is_none()
                                    || m.year.is_none())
                        })
                        .cloned(),
                );
                let mut seasons: BTreeMap<u8, Vec<Movie>> = BTreeMap::new();
                for it in pool {
                    let (_, sn) = self.series_key_of(&it.title);
                    seasons.entry(sn.unwrap_or(0)).or_default().push(it);
                }
                let multi = seasons.len() > 1;
                for (sn, mut vers) in seasons {
                    vers.sort_by(|a, b| b.date.cmp(&a.date));
                    if multi || sn > 0 {
                        let label = if sn == u8::MAX {
                            "Série completa".to_string()
                        } else if sn > 0 {
                            format!("Temporada {sn}")
                        } else {
                            "Outras versões".to_string()
                        };
                        ui.add_space(12.0);
                        // cor do cabeçalho = gêneros da temporada
                        let tcol = vers
                            .first()
                            .map(|mv| movie_accent(mv))
                            .unwrap_or(egui::Color32::WHITE);
                        ui.with_layout(
                            egui::Layout::centered_and_justified(egui::Direction::TopDown),
                            |ui| {
                                ui.label(
                                    egui::RichText::new(label)
                                        .size(15.0)
                                        .strong()
                                        .color(tcol),
                                );
                            },
                        );
                    }
                    self.draw_version_audio_groups(ui, &vers, m.id, col_w, margin);
                }
            } else {
                // filmes: versões do mesmo título (dublado/dual/legendado)
                let target_title = norm(&m.title);
                let mut versions: Vec<Movie> = vec![m.clone()];
                versions.extend(
                    self.catalog
                        .iter()
                        .filter(|o| {
                            o.id != m.id
                                && o.year == m.year
                                && (o.title == m.title
                                    || norm(&o.title) == target_title)
                        })
                        .cloned(),
                );
                // ordena por data (mais recente primeiro) dentro de cada grupo
                versions.sort_by(|a, b| b.date.cmp(&a.date));
                self.draw_version_audio_groups(ui, &versions, m.id, col_w, margin);
            }

            // ============ "Mais como este" ============
            self.draw_similar_row(ui, m);
            // respiro abaixo da fileira: ~45px entre o último card e
            // a borda inferior da janela quando o scroll chega no fim
            ui.add_space(45.0);
        });
    }

    /// Fileira "Mais como este" no fim da página de detalhe: títulos
    /// do catálogo com gêneros em comum e sinopse parecida.
    fn draw_similar_row(&mut self, ui: &mut egui::Ui, m: &Movie) {
        let cached = self
            .similar_cache
            .get(&m.id)
            .filter(|(n, _)| *n == self.catalog.len())
            .map(|(_, v)| v.clone());
        let items = match cached {
            Some(v) => v,
            None => {
                let v = self.compute_similar(m);
                self.similar_cache
                    .insert(m.id, (self.catalog.len(), v.clone()));
                v
            }
        };
        if items.len() < 4 {
            return;
        }
        ui.add_space(18.0);
        let key = effective_genres(m).into_iter().next().unwrap_or_default();
        let row = HomeRow {
            label: "Mais como este".to_string(),
            key,
            items,
            hero: false,
        };
        // rid na faixa 1M+hash do id — não colide com fileiras 'h'/'g'
        let row_id = 1_000_000usize
            .wrapping_add((m.id as usize).wrapping_mul(2654435761) % 1_000_000);
        // cards ~18% maiores — a fileira é o "rodapé nobre" do detalhe
        let (clicked, _) = self.home_row(ui, &row, row_id, false, 1.18);
        if let Some((idx, rect)) = clicked {
            let mv = self.catalog[idx].clone();
            self.go_page(Page::Detail(mv), AnimMode::Push, Some(rect));
        }
    }

    /// Índices dos títulos mais parecidos com `m`: gêneros em comum
    /// pesam mais; ano próximo e palavras de sinopse compartilhadas
    /// desempacam. Exclui o próprio título e outras versões/temporadas
    /// dele (já aparecem na seção de versões).
    fn compute_similar(&self, m: &Movie) -> Vec<usize> {
        let mg: HashSet<String> = effective_genres(m).into_iter().collect();
        let mwords = synopsis_words(&m.synopsis);
        let mt = norm(&m.title);
        let (sbase, _) = self.series_key_of(&m.title);
        let my = m.year.unwrap_or(0);
        let mut scored: Vec<(i32, usize)> = Vec::new();
        for (i, o) in self.catalog.iter().enumerate() {
            if o.id == m.id || norm(&o.title) == mt {
                continue;
            }
            if m.is_series && self.series_key_of(&o.title).0 == sbase {
                continue;
            }
            let shared = effective_genres(o)
                .iter()
                .filter(|k| mg.contains(*k))
                .count() as i32;
            if shared == 0 && mwords.is_empty() {
                continue;
            }
            let mut score = shared * 100;
            if my != 0
                && let Some(oy) = o.year
            {
                let d = (oy as i32 - my as i32).abs();
                score += (10 - d.min(10)).max(0);
            }
            if !mwords.is_empty() {
                if let Some(s) = &o.synopsis {
                    score += synopsis_words(&Some(s.clone()))
                        .intersection(&mwords)
                        .count()
                        .min(30) as i32;
                }
            }
            if score > 0 {
                scored.push((score, i));
            }
        }
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| {
                    self.catalog[b.1]
                        .imdb
                        .partial_cmp(&self.catalog[a.1].imdb)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| self.catalog[b.1].date.cmp(&self.catalog[a.1].date))
        });
        scored.into_iter().take(24).map(|(_, i)| i).collect()
    }

    /// Renderiza as seções parseadas do post exatamente como no site:
    /// título da seção centralizado e colorido por tipo de áudio, itens
    /// ("Episódio 01:") com um botão por link na ordem do post.
    fn draw_post_sections(
        &mut self,
        ui: &mut egui::Ui,
        versions: &[Movie],
        current_id: u64,
        col_w: f32,
        margin: f32,
    ) {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(margin);
            ui.vertical(|ui| {
                ui.set_max_width(col_w);
                for v in versions {
                    // temporada do post ("2ª Temporada" → 2) — entra
                    // na tag abreviada do episódio "E05S02"
                    let season = self.series_key_of(&v.title).1;
                    // descrição técnica da versão — exibida acima quando
                    // há mais de uma versão E usada como texto do botão
                    // quando a âncora do post é genérica ("Download Magnet")
                    let mut desc: Vec<String> = Vec::new();
                    if !v.qualities.is_empty() {
                        desc.push(v.qualities.join("/"));
                    }
                    if let Some(f) = &v.format {
                        desc.push(f.clone());
                    }
                    if let Some(sz) = &v.size {
                        desc.push(sz.clone());
                    }
                    if let Some(d) = &v.duration {
                        desc.push(d.clone());
                    }
                    let desc_label = desc.join("  •  ");
                    if versions.len() > 1 && !desc_label.is_empty() {
                        ui.label(
                            egui::RichText::new(&desc_label)
                                .size(11.5)
                                .italics()
                                .color(egui::Color32::GRAY),
                        );
                    }
                    // rótulos ricos dos magnets ("Episódio 05 • Dublado •
                    // 1080p • 2GB") — itens de seção com label vazio/lixo
                    // recuperam a numeração do episódio por aqui
                    let magnet_labels: std::collections::HashMap<String, String> = v
                        .magnets
                        .iter()
                        .map(|ml| (ml.magnet.to_lowercase(), ml.label.clone()))
                        .collect();
                    for sec in &v.sections {
                        // cor da seção = áudio do post misturado com os
                        // gêneros do título (fica colorido mas semântico)
                        let acol = mix_color(
                            Self::audio_badge_color(section_audio(&sec.title)),
                            movie_accent(v),
                            0.45,
                        );
                        ui.add_space(8.0);
                        ui.with_layout(
                            egui::Layout::centered_and_justified(egui::Direction::TopDown),
                            |ui| {
                                ui.label(
                                    egui::RichText::new(&sec.title)
                                        .size(14.0)
                                        .strong()
                                        .color(acol),
                                );
                            },
                        );
                        ui.add_space(4.0);
                        for item in &sec.items {
                            // specs: (texto do botão, é magnet, url) —
                            // fileira "Episódio NN: [720p] [1080p]" como
                            // no post, centralizada quando couber
                            let mut specs: Vec<(String, bool, String)> =
                                Vec::with_capacity(item.links.len());
                            for l in &item.links {
                                if l.url.starts_with("magnet:") {
                                    // texto da âncora limpo ("Download
                                    // Dublado 1080p" → "Dublado 1080p");
                                    // genérico/vazio → resto do rótulo
                                    // rico do magnet → descrição técnica
                                    let anchor = l
                                        .text
                                        .replace("Download", "")
                                        .replace("download", "")
                                        .replace("Torrent", "")
                                        .replace("torrent", "")
                                        .replace("Magnet", "")
                                        .replace("magnet", "")
                                        .split_whitespace()
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    let ml = magnet_labels.get(&l.url.to_lowercase());
                                    // episódio do item: label útil ou
                                    // 1ª parte do rótulo rico — vai
                                    // DENTRO do botão abreviado
                                    // ("Episódio 05" + temp.2 → "E05S02")
                                    let ep_src: Option<String> =
                                        if meaningful_label(&item.label) {
                                            Some(
                                                item.label
                                                    .trim_end_matches(':')
                                                    .trim()
                                                    .to_string(),
                                            )
                                        } else {
                                            ml.and_then(|m| {
                                                m.split(" • ").next()
                                            })
                                            .filter(|p| {
                                                p.starts_with("Episódio")
                                                    || episode_nums(p).is_some()
                                            })
                                            .map(|s| s.to_string())
                                        };
                                    let ep =
                                        ep_src.and_then(|s| ep_tag(&s, season));
                                    // áudio: rótulo do magnet →
                                    // seção → versão (+ oficialidade)
                                    let audio_txt = ml
                                        .and_then(|m| magnet_audio(m))
                                        .or_else(|| {
                                            let a =
                                                section_audio(&sec.title);
                                            (a != AudioType::Desconhecido)
                                                .then(|| a.label().to_string())
                                        })
                                        .or_else(|| {
                                            (v.audio
                                                != AudioType::Desconhecido)
                                                .then(|| {
                                                    v.audio.label().to_string()
                                                })
                                        })
                                        .map(|a| audio_tag(v, &a))
                                        .unwrap_or_default();
                                    let mut t = if !anchor.is_empty() {
                                        anchor
                                    } else if let Some(ml) = ml {
                                        // tira episódio (vai pro lead) e
                                        // áudio (já está no cabeçalho)
                                        let rest = ml
                                            .split(" • ")
                                            .skip_while(|p| {
                                                p.starts_with("Episódio")
                                            })
                                            .filter(|p| {
                                                !matches!(
                                                    *p,
                                                    "Dublado" | "Legendado" | "Dual"
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                            .join(" • ");
                                        if rest.trim().is_empty() {
                                            if desc_label.is_empty() {
                                                "Download".to_string()
                                            } else {
                                                desc_label.clone()
                                            }
                                        } else {
                                            rest
                                        }
                                    } else if !desc_label.is_empty() {
                                        desc_label.clone()
                                    } else {
                                        "Download".to_string()
                                    };
                                    // tipo de áudio já é parte
                                    // própria do botão — remove
                                    // menções soltas do conteúdo
                                    if !audio_txt.is_empty() {
                                        t = strip_audio_words(&t);
                                    }
                                    if v.id == current_id {
                                        t.push_str("   (esta versão)");
                                    }
                                    // composição final: episódio •
                                    // áudio • conteúdo — tudo dentro
                                    let mut parts: Vec<String> = Vec::new();
                                    if let Some(e) = ep {
                                        parts.push(e);
                                    }
                                    if !audio_txt.is_empty() {
                                        parts.push(audio_txt);
                                    }
                                    if !t.trim().is_empty()
                                        && t.trim() != "Download"
                                    {
                                        parts.push(t);
                                    }
                                    let full = if parts.is_empty() {
                                        "Download".to_string()
                                    } else {
                                        parts.join(" • ")
                                    };
                                    specs.push((
                                        format!("⬇  {full}"),
                                        true,
                                        l.url.clone(),
                                    ));
                                } else {
                                    let t = if l.text.is_empty() {
                                        "link".to_string()
                                    } else {
                                        l.text.clone()
                                    };
                                    specs.push((format!("🔗  {t}"), false, l.url.clone()));
                                }
                            }
                            // lead: label do item se útil; senão o
                            // episódio do rótulo rico do 1º magnet do item
                            let lead_owned;
                            let lead: Option<&str> = if meaningful_label(&item.label) {
                                Some(item.label.as_str())
                            } else {
                                lead_owned = item
                                    .links
                                    .iter()
                                    .find(|l| l.url.starts_with("magnet:"))
                                    .and_then(|l| {
                                        magnet_labels.get(&l.url.to_lowercase())
                                    })
                                    .and_then(|ml| {
                                        ml.split(" • ").next().and_then(|p| {
                                            p.starts_with("Episódio")
                                                .then(|| p.to_string())
                                        })
                                    });
                                lead_owned.as_deref()
                            };
                            let ctx = ui.ctx().clone();
                            // a descrição do episódio/agora vai
                            // dentro dos botões — o lead lateral só
                            // resta pra itens sem links (só texto)
                            specs_row(
                                ui,
                                if specs.is_empty() { lead } else { None },
                                &specs,
                                |url| self.start_download_magnet(v, Some(url)),
                                |url| ctx.open_url(egui::OpenUrl::new_tab(url)),
                            );
                        }
                    }
                    // magnets que nenhuma seção do post cobriu (ex.:
                    // legendado solto) viram seção extra ~20px abaixo
                    // dos botões — o post nem sempre tem ":: LEGENDADO ::"
                    let covered: std::collections::HashSet<String> = v
                        .sections
                        .iter()
                        .flat_map(|s| s.items.iter())
                        .flat_map(|i| i.links.iter())
                        .filter(|l| l.url.starts_with("magnet:"))
                        .map(|l| l.url.to_lowercase())
                        .collect();
                    let leftover: Vec<&MagnetLink> = v
                        .magnets
                        .iter()
                        .filter(|ml| {
                            !covered.contains(&ml.magnet.to_lowercase())
                        })
                        .collect();
                    if !leftover.is_empty() {
                        ui.add_space(20.0);
                        // título = áudio predominante dos magnets
                        // restantes; cor = áudio misturado com gêneros
                        let mut audios: Vec<String> = Vec::new();
                        for ml in &leftover {
                            if let Some(a) = magnet_audio(&ml.label) {
                                if !audios.contains(&a) {
                                    audios.push(a);
                                }
                            }
                        }
                        let (ltitle, lat) = if audios.len() == 1 {
                            let at = match audios[0].as_str() {
                                "Dublado" => AudioType::Dublado,
                                "Dual" => AudioType::Dual,
                                "Legendado" => AudioType::Legendado,
                                _ => AudioType::Desconhecido,
                            };
                            (audios[0].to_uppercase(), at)
                        } else {
                            (v.audio.label().to_uppercase(), v.audio)
                        };
                        let acol = mix_color(
                            Self::audio_badge_color(lat),
                            movie_accent(v),
                            0.45,
                        );
                        ui.with_layout(
                            egui::Layout::centered_and_justified(
                                egui::Direction::TopDown,
                            ),
                            |ui| {
                                ui.label(
                                    egui::RichText::new(&ltitle)
                                        .size(14.0)
                                        .strong()
                                        .color(acol),
                                );
                            },
                        );
                        ui.add_space(4.0);
                        // um botão por magnet, mesmo formato dos
                        // demais: "E05S01 • Legendado • 720p • 2GB"
                        let mut specs: Vec<(String, bool, String)> =
                            Vec::with_capacity(leftover.len());
                        for ml in &leftover {
                            let mut parts: Vec<String> = Vec::new();
                            let mut rest: Vec<String> = Vec::new();
                            for (pi, p) in
                                ml.label.split(" • ").enumerate()
                            {
                                let p = p.trim();
                                if p.is_empty() {
                                    continue;
                                }
                                if pi == 0
                                    && (p.starts_with("Episódio")
                                        || episode_nums(p).is_some())
                                {
                                    if let Some(e) = ep_tag(p, season) {
                                        parts.push(e);
                                    }
                                } else if matches!(
                                    p,
                                    "Dublado" | "Dual" | "Legendado"
                                ) {
                                    // áudio entra como parte própria
                                } else {
                                    rest.push(p.to_string());
                                }
                            }
                            if let Some(a) = magnet_audio(&ml.label) {
                                parts.push(audio_tag(v, &a));
                            }
                            parts.extend(rest);
                            if parts.is_empty() && !desc_label.is_empty() {
                                parts.push(desc_label.clone());
                            }
                            if parts.is_empty() {
                                parts.push("Download".to_string());
                            }
                            specs.push((
                                format!("⬇  {}", parts.join(" • ")),
                                true,
                                ml.magnet.clone(),
                            ));
                        }
                        specs_row(
                            ui,
                            None,
                            &specs,
                            |url| self.start_download_magnet(v, Some(url)),
                            |_| {},
                        );
                    }
                }
            });
        });
        ui.add_space(margin);
    }

    /// Botões de download agrupados por tipo de áudio
    /// (Dublado → Dual → Legendado → ?), coluna centralizada.
    fn draw_version_audio_groups(
        &mut self,
        ui: &mut egui::Ui,
        versions: &[Movie],
        current_id: u64,
        col_w: f32,
        margin: f32,
    ) {
        // posts com estrutura parseada → replica o layout original do
        // post: seções de áudio (":: LEGENDADO ::") com itens e links
        if versions.iter().any(|v| !v.sections.is_empty()) {
            self.draw_post_sections(ui, versions, current_id, col_w, margin);
            return;
        }
        let group_order = [
            AudioType::Dublado,
            AudioType::Dual,
            AudioType::Legendado,
            AudioType::Desconhecido,
        ];
        // posts de série misturam seções de áudio dentro do mesmo post
        // (":: DUBLADO ::" + ":: LEGENDADO ::") — divide cada versão pelos
        // áudios detectados nos magnets pra página ficar igual ao post
        let mut expanded: Vec<Movie> = Vec::new();
        'ver: for v in versions {
            if v.magnets.len() > 1 {
                let mut audios: Vec<String> = Vec::new();
                let mut unlabeled: Vec<MagnetLink> = Vec::new();
                for ml in &v.magnets {
                    match magnet_audio(&ml.label) {
                        Some(a) => {
                            if !audios.iter().any(|x| *x == a) {
                                audios.push(a);
                            }
                        }
                        None => unlabeled.push(ml.clone()),
                    }
                }
                if audios.len() > 1 {
                    for a in audios {
                        let mut mv = v.clone();
                        mv.magnets.retain(|ml| {
                            magnet_audio(&ml.label).as_deref() == Some(a.as_str())
                        });
                        mv.audio = match a.as_str() {
                            "Dublado" => AudioType::Dublado,
                            "Dual" => AudioType::Dual,
                            "Legendado" => AudioType::Legendado,
                            _ => mv.audio,
                        };
                        expanded.push(mv);
                    }
                    if !unlabeled.is_empty() {
                        let mut mv = v.clone();
                        mv.magnets = unlabeled;
                        expanded.push(mv);
                    }
                    continue 'ver;
                }
            }
            expanded.push(v.clone());
        }
        let versions = &expanded;
        let mut any_group = false;
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(margin);
            ui.vertical(|ui| {
                ui.set_max_width(col_w);
                for &at in &group_order {
                    let group: Vec<&Movie> =
                        versions.iter().filter(|v| v.audio == at).collect();
                    if group.is_empty() {
                        continue;
                    }
                    any_group = true;
                    let gcol = Self::audio_badge_color(at);
                    ui.add_space(8.0);
                    // cabeçalho centralizado
                    ui.with_layout(
                        egui::Layout::centered_and_justified(egui::Direction::TopDown),
                        |ui| {
                            ui.label(
                                egui::RichText::new(at.label().to_uppercase())
                                    .size(14.0)
                                    .strong()
                                    .color(gcol),
                            );
                        },
                    );
                    ui.add_space(6.0);
                    for v in group {
                        // temporada do post + tipo de áudio do grupo —
                        // ambos viram parte do texto dentro do botão
                        let season = self.series_key_of(&v.title).1;
                        let audio_txt = audio_tag(v, at.label());
                        // links do post: vários magnets (dublado/
                        // legendado/dual/qualidade) viram botões próprios;
                        // cache antigo sem `magnets` cai no magnet único
                        let links: Vec<(String, String)> = if !v.magnets.is_empty() {
                            v.magnets
                                .iter()
                                .map(|ml| (ml.label.clone(), ml.magnet.clone()))
                                .collect()
                        } else {
                            v.magnet
                                .clone()
                                .map(|u| (String::new(), u))
                                .into_iter()
                                .collect()
                        };
                        // descrição da versão dentro do próprio botão
                        let mut desc: Vec<String> = Vec::new();
                        if !v.qualities.is_empty() {
                            desc.push(v.qualities.join("/"));
                        }
                        if let Some(f) = &v.format {
                            desc.push(f.clone());
                        }
                        if let Some(sz) = &v.size {
                            desc.push(sz.clone());
                        }
                        if let Some(d) = &v.duration {
                            desc.push(d.clone());
                        }
                        let desc_label = desc.join("  •  ");
                        // posts de série têm um magnet por episódio×qualidade
                        // (rótulo "Episódio NN • Áudio • 720p") — agrupa
                        // episódios consecutivos num sub-grupo com um botão
                        // por qualidade; o resto fica flat como antes
                        let mut groups: Vec<(String, Vec<(String, String)>)> =
                            Vec::new();
                        for l in links {
                            let ep = l
                                .0
                                .split(" • ")
                                .next()
                                .filter(|p| p.starts_with("Episódio"))
                                .map(|p| p.to_string());
                            match ep {
                                Some(e) => {
                                    if let Some((_, v)) =
                                        groups.last_mut().filter(|(k, _)| *k == e)
                                    {
                                        v.push(l);
                                    } else {
                                        groups.push((e, vec![l]));
                                    }
                                }
                                None => {
                                    if let Some((_, v)) = groups
                                        .last_mut()
                                        .filter(|(k, _)| k.is_empty())
                                    {
                                        v.push(l);
                                    } else {
                                        groups.push((String::new(), vec![l]));
                                    }
                                }
                            }
                        }
                        for (gkey, glinks) in groups {
                            // specs por link: "Episódio 01: [720p] [1080p]"
                            // — label do episódio ao lado dos botões,
                            // como no post
                            let mut specs: Vec<(String, bool, String)> =
                                Vec::with_capacity(glinks.len());
                            for (mlabel, mun) in glinks {
                                // texto do botão do site ("Download Dublado
                                // 1080p") limpo; fallback = descrição técnica
                                let mut label = if mlabel.is_empty() {
                                    desc_label.clone()
                                } else if !gkey.is_empty() {
                                    // episódio: botão mostra só qualidade/tamanho
                                    // ("Episódio 01 • Legendado • 720p" → "720p")
                                    mlabel
                                        .split(" • ")
                                        .skip_while(|p| p.starts_with("Episódio"))
                                        .filter(|p| {
                                            !matches!(*p, "Dublado" | "Legendado" | "Dual")
                                        })
                                        .collect::<Vec<_>>()
                                        .join(" • ")
                                } else {
                                    mlabel
                                        .replace("Download", "")
                                        .replace("download", "")
                                        .replace("Torrent", "")
                                        .replace("torrent", "")
                                        .replace("Magnet", "")
                                        .replace("magnet", "")
                                        .split_whitespace()
                                        .collect::<Vec<_>>()
                                        .join(" ")
                                };
                                // rótulo que limpa pra vazio ("Download
                                // Magnet", "720p" solto etc.) cai na
                                // descrição técnica — botão nunca fica
                                // sem dizer o que baixa
                                if label.trim().is_empty() {
                                    label = if desc_label.is_empty() {
                                        "Download".into()
                                    } else {
                                        desc_label.clone()
                                    };
                                }
                                // tipo de áudio já é parte própria
                                // do botão — remove menções soltas
                                if !audio_txt.is_empty() {
                                    label = strip_audio_words(&label);
                                }
                                if v.id == current_id {
                                    label.push_str("   (esta versão)");
                                }
                                // composição: episódio • áudio •
                                // conteúdo — tudo dentro do botão
                                let mut parts: Vec<String> = Vec::new();
                                if let Some(e) = ep_tag(&gkey, season) {
                                    parts.push(e);
                                }
                                if !audio_txt.is_empty() {
                                    parts.push(audio_txt.clone());
                                }
                                if !label.trim().is_empty()
                                    && label.trim() != "Download"
                                {
                                    parts.push(label);
                                }
                                let full = if parts.is_empty() {
                                    "Download".to_string()
                                } else {
                                    parts.join(" • ")
                                };
                                specs.push((
                                    format!("⬇  {full}"),
                                    true,
                                    mun,
                                ));
                            }
                            // a descrição do episódio/agora vai
                            // dentro dos botões — sem lead lateral
                            specs_row(
                                ui,
                                None,
                                &specs,
                                |url| self.start_download_magnet(v, Some(url)),
                                |_| {},
                            );
                            ui.add_space(4.0);
                        }
                    }
                }
            });
            ui.add_space(margin);
        });
        if !any_group {
            ui.add_space(8.0);
            ui.with_layout(
                egui::Layout::centered_and_justified(egui::Direction::TopDown),
                |ui| {
                    ui.label(
                        egui::RichText::new("Nenhuma outra versão encontrada.")
                            .italics()
                            .color(egui::Color32::GRAY),
                    );
                },
            );
        }
    }

    fn downloads_page(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Pasta de destino:");
                if ui
                    .add(egui::TextEdit::singleline(&mut self.download_dir_input).desired_width(360.0))
                    .changed()
                {
                    self.prefs_dirty = true;
                    // pasta válida → motor torrent passa a baixar nela
                    let p = PathBuf::from(self.download_dir_input.trim());
                    if p.is_dir() {
                        let _ = self.tm.cmd_tx.send(Cmd::SetDir(p));
                    }
                }
                if ui.button("Alterar…").clicked() {
                    if let Some(p) = rfd_like_folder() {
                        self.download_dir_input = p;
                        self.prefs_dirty = true;
                        let pb = PathBuf::from(self.download_dir_input.trim());
                        if pb.is_dir() {
                            let _ = self.tm.cmd_tx.send(Cmd::SetDir(pb));
                        }
                    }
                }
                if ui.button("Abrir pasta").clicked() {
                    let _ = open::that(&self.download_dir_input);
                }
            });
            ui.horizontal(|ui| {
                ui.label("Limite de banda:");
                ui.label("↓");
                ui.add(
                    egui::TextEdit::singleline(&mut self.dl_limit_input)
                        .desired_width(70.0)
                        .hint_text("KB/s"),
                );
                ui.label("↑");
                ui.add(
                    egui::TextEdit::singleline(&mut self.ul_limit_input)
                        .desired_width(70.0)
                        .hint_text("KB/s"),
                );
                if ui.button("Aplicar").clicked() {
                    let dl = self
                        .dl_limit_input
                        .trim()
                        .parse::<u32>()
                        .unwrap_or(0);
                    let ul = self
                        .ul_limit_input
                        .trim()
                        .parse::<u32>()
                        .unwrap_or(0);
                    let _ = self.tm.cmd_tx.send(Cmd::SetLimits {
                        download_kbps: dl,
                        upload_kbps: ul,
                    });
                    self.toast = Some(("Limite de banda aplicado".into(), Instant::now()));
                }
                ui.label(
                    egui::RichText::new("(vazio = ilimitado)")
                        .italics()
                        .color(egui::Color32::GRAY)
                        .small(),
                );
            });
            ui.add_space(8.0);
            // adicionar torrent por link: aceita magnet: (hex/base32) e
            // URL de arquivo .torrent — amplia as fontes além do site
            ui.horizontal(|ui| {
                ui.label("Adicionar link:");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.magnet_input)
                        .desired_width(420.0)
                        .hint_text("magnet:?xt=... ou https://....torrent"),
                );
                let link = self.magnet_input.trim().to_string();
                let valid = link.starts_with("magnet:")
                    || (link.starts_with("http") && link.contains(".torrent"));
                if ui
                    .add_enabled(valid, egui::Button::new("Baixar"))
                    .clicked()
                {
                    self.enqueue_dl(
                        link.clone(),
                        "Torrent (link manual)".into(),
                        None,
                        false,
                    );
                    self.magnet_input.clear();
                    self.toast = Some(("Download adicionado".into(), Instant::now()));
                }
                if resp.hovered() {
                    ui.label(
                        egui::RichText::new("magnet ou .torrent")
                            .italics()
                            .color(egui::Color32::GRAY)
                            .small(),
                    );
                }
            });
            ui.add_space(8.0);
            ui.separator();

            if self.downloads.is_empty() {
                ui.add_space(20.0);
                ui.label(egui::RichText::new("Nenhum download na fila.").italics().color(egui::Color32::GRAY));
            }
            for d in self.downloads.clone() {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new(&d.name).strong());
                            let peers_txt = if d.peers == 0
                                && matches!(
                                    d.state,
                                    DlState::Downloading | DlState::Resolving
                                )
                            {
                                "0 peers — swarm pode estar morto".to_string()
                            } else {
                                format!("{} peers", d.peers)
                            };
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} • {} • {} • {}",
                                    d.state.label(),
                                    fmt_bytes(d.progress_bytes),
                                    peers_txt,
                                    if d.downloaded_per_sec > 0 {
                                        format!("↓ {}", fmt_bytes(d.downloaded_per_sec))
                                    } else {
                                        String::new()
                                    }
                                ))
                                .small()
                                .color(egui::Color32::GRAY),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            match d.state {
                                DlState::Paused => {
                                    if ui.button("▶").clicked() {
                                        let _ = self.tm.cmd_tx.send(Cmd::Resume(d.id));
                                    }
                                }
                                DlState::Downloading | DlState::Resolving | DlState::Seeding => {
                                    if ui.button("⏸").clicked() {
                                        let _ = self.tm.cmd_tx.send(Cmd::Pause(d.id));
                                    }
                                }
                                _ => {}
                            }
                            if ui.button("🗑").clicked() {
                                let _ = self.tm.cmd_tx.send(Cmd::Remove(d.id, false));
                            }
                            if !d.output_folder.is_empty()
                                && ui.button("📁").clicked()
                            {
                                let _ = open::that(&d.output_folder);
                            }
                        });
                    });
                    if matches!(d.state, DlState::Seeding) {
                        // concluído: some a barra — fica só a capa
                        if let Some(poster) = &d.poster {
                            ui.add(
                                egui::Image::from_uri(poster)
                                    .fit_to_exact_size(egui::vec2(60.0, 90.0)),
                            );
                        }
                    } else {
                        let pct = d.progress() * 100.0;
                        progress_bar(
                            ui,
                            d.progress(),
                            &format!(
                                "{pct:.0}% • ↓{}/s • ↑{}/s",
                                fmt_bytes(d.downloaded_per_sec),
                                fmt_bytes(d.uploaded_per_sec)
                            ),
                        );
                    }
                    // progresso por arquivo (packs de série têm dezenas de
                    // episódios — mostra os que ainda não completaram)
                    let pending_files: Vec<_> = d
                        .files
                        .iter()
                        .filter(|f| f.frac() < 0.999)
                        .collect();
                    if pending_files.len() > 1 {
                        ui.add_space(4.0);
                        for f in pending_files.iter().take(6) {
                            let name: String = f
                                .name
                                .rsplit(['\\', '/'])
                                .next()
                                .unwrap_or(&f.name)
                                .chars()
                                .take(48)
                                .collect();
                            ui.label(
                                egui::RichText::new(format!(
                                    "  ▸ {name} — {:.0}%",
                                    f.frac() * 100.0
                                ))
                                .size(11.0)
                                .color(egui::Color32::from_gray(160)),
                            );
                        }
                        if pending_files.len() > 6 {
                            ui.label(
                                egui::RichText::new(format!(
                                    "  … e mais {} arquivos",
                                    pending_files.len() - 6
                                ))
                                .size(11.0)
                                .italics()
                                .color(egui::Color32::GRAY),
                            );
                        }
                    }
                    // seleção de episódios: packs de série entram pausados
                    // — o usuário marca os episódios e clica ▶ pra baixar
                    if d.state == DlState::Paused && d.files.len() > 1 {
                        ui.label(
                            egui::RichText::new(
                                "Pausado — escolha os episódios e clique ▶ para iniciar",
                            )
                            .size(11.5)
                            .italics()
                            .color(egui::Color32::from_rgb(255, 200, 90)),
                        );
                    }
                    if d.files.len() > 1 {
                        let open = self.ep_open.contains(&d.id);
                        if ui
                            .button(if open {
                                "▾ Escolher episódios"
                            } else {
                                "▸ Escolher episódios"
                            })
                            .clicked()
                        {
                            if open {
                                self.ep_open.remove(&d.id);
                            } else {
                                self.ep_open.insert(d.id);
                            }
                        }
                        if open {
                            ui.indent(format!("ep_sel_{id}", id = d.id), |ui| {
                                // seleção default = todos os arquivos
                                let sel = self.ep_sel.entry(d.id).or_insert_with(|| {
                                    d.files.iter().map(|f| f.index).collect()
                                });
                                let mut changed = false;
                                for f in &d.files {
                                    let short: String = f
                                        .name
                                        .rsplit(['\\', '/'])
                                        .next()
                                        .unwrap_or(&f.name)
                                        .chars()
                                        .take(52)
                                        .collect();
                                    let mut c = sel.contains(&f.index);
                                    if ui
                                        .checkbox(
                                            &mut c,
                                            format!(
                                                "{}  —  {:.0}%",
                                                short,
                                                f.frac() * 100.0
                                            ),
                                        )
                                        .changed()
                                    {
                                        if c {
                                            sel.insert(f.index);
                                        } else {
                                            sel.remove(&f.index);
                                        }
                                        changed = true;
                                    }
                                }
                                if changed {
                                    let files: Vec<usize> =
                                        sel.iter().copied().collect();
                                    let _ = self.tm.cmd_tx.send(Cmd::SetOnlyFiles {
                                        id: d.id,
                                        files,
                                    });
                                }
                            });
                        }
                    }
                });
                ui.add_space(6.0);
            }

            // fila de downloads: próximos esperando o slot liberar
            if !self.dl_queue.is_empty() {
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Na fila de downloads ({})",
                        self.dl_queue.len()
                    ))
                    .strong(),
                );
                let qnames: Vec<String> = self
                    .dl_queue
                    .iter()
                    .map(|q| q.name.clone())
                    .collect();
                for (qi, qname) in qnames.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{}. {qname}", qi + 1))
                                .small()
                                .color(egui::Color32::GRAY),
                        );
                        if ui.small_button("🗑").clicked() {
                            self.dl_queue.remove(qi);
                        }
                    });
                }
            }
        });
    }

    fn downloaded_page(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            // seeding ao vivo que ainda não foi registrado
            let mut recs = self.downloaded.clone();
            for d in &self.downloads {
                if matches!(d.state, DlState::Seeding) && !d.output_folder.is_empty() {
                    if !recs.iter().any(|r| r.folder == d.output_folder && r.name == d.name) {
                        recs.push(DownloadedRec {
                            name: d.name.clone(),
                            folder: d.output_folder.clone(),
                            size: d.total_bytes,
                            date: today_str(),
                            poster: d.poster.clone(),
                        });
                    }
                }
            }
            if recs.is_empty() {
                ui.add_space(20.0);
                ui.label(
                    egui::RichText::new("Nenhum título baixado ainda.")
                        .italics()
                        .color(egui::Color32::GRAY),
                );
                return;
            }
            for r in recs.iter() {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        if let Some(poster) = &r.poster {
                            ui.add(egui::Image::from_uri(poster).fit_to_exact_size(egui::vec2(60.0, 90.0)));
                        } else {
                            ui.add_sized(egui::vec2(60.0, 90.0), egui::Label::new(""));
                        }
                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new(&r.name).strong());
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} • baixado em {}",
                                    fmt_bytes(r.size),
                                    r.date
                                ))
                                .small()
                                .color(egui::Color32::GRAY),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = if let Some(ref conf) = self.pending_delete_confirm {
                                if conf.folder == r.folder && conf.name == r.name {
                                    "Confirmar?"
                                } else {
                                    "🗑"
                                }
                            } else {
                                "🗑"
                            };
                            if ui.button(label).clicked() {
                                if self.pending_delete_confirm.is_some() {
                                    let confirm = self.pending_delete_confirm.take().unwrap();
                                    if confirm.folder == r.folder && confirm.name == r.name {
                                        let folder = confirm.folder.clone();
                                        self.downloaded.retain(|x| !(x.folder == r.folder && x.name == r.name));
                                        self.prefs_dirty = true;
                                        std::thread::spawn(move || {
                                            let _ = std::fs::remove_dir_all(&folder);
                                        });
                                    }
                                } else {
                                    self.pending_delete_confirm = Some(r.clone());
                                }
                            }
                            if ui.button("📁").clicked() {
                                let _ = open::that(&r.folder);
                            }
                            if ui.button("▶ Assistir").clicked() {
                                if let Some(f) = find_video(&r.folder) {
                                    let _ = open::that(f);
                                } else {
                                    let _ = open::that(&r.folder);
                                }
                            }
                        });
                    });
                });
                ui.add_space(6.0);
            }
        });
    }
}

fn today_str() -> String {
    // data local simples via SystemTime
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // conversão civil aproximada (dias desde epoch)
    let days = secs / 86400;
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    // algoritmo de Howard Hinnant
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// procura o maior arquivo de vídeo dentro da pasta do torrent
fn find_video(dir: &str) -> Option<String> {
    const EXTS: &[&str] = &["mkv", "mp4", "avi", "wmv", "mov", "m4v", "ts", "mpg"];
    let mut best: Option<(u64, std::path::PathBuf)> = None;
    let mut stack = vec![PathBuf::from(dir)];
    let mut visited = 0;
    while let Some(d) = stack.pop() {
        visited += 1;
        if visited > 5000 {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                if EXTS.contains(&ext.to_lowercase().as_str()) {
                    if let Ok(md) = e.metadata() {
                        if best.as_ref().map_or(true, |(s, _)| md.len() > *s) {
                            best = Some((md.len(), p));
                        }
                    }
                }
            }
        }
    }
    best.map(|(_, p)| p.to_string_lossy().into_owned())
}

fn rfd_like_folder() -> Option<String> {
    // sem dep extra: usa o diálogo nativo do Windows via PowerShell
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms; $f = New-Object System.Windows.Forms.FolderBrowserDialog; if ($f.ShowDialog() -eq 'OK') { $f.SelectedPath }",
        ])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Diálogo nativo de "salvar como" (.json) via PowerShell.
fn rfd_save_json(default_name: &str) -> Option<String> {
    let ps = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $f = New-Object System.Windows.Forms.SaveFileDialog; \
         $f.Filter = 'JSON (*.json)|*.json|Todos (*.*)|*.*'; \
         $f.FileName = '{}'; \
         if ($f.ShowDialog() -eq 'OK') {{ $f.FileName }}",
        default_name.replace('\'', "''")
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Diálogo nativo de "abrir arquivo" (.json) via PowerShell.
fn rfd_open_json() -> Option<String> {
    let out = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Add-Type -AssemblyName System.Windows.Forms; \
             $f = New-Object System.Windows.Forms.OpenFileDialog; \
             $f.Filter = 'JSON (*.json)|*.json|Todos (*.*)|*.*'; \
             if ($f.ShowDialog() -eq 'OK') { $f.FileName }",
        ])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn urlenc(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " -_.~".contains(c) {
                c.to_string()
            } else {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf)
                    .bytes()
                    .map(|b| format!("%{b:02X}"))
                    .collect()
            }
        })
        .collect()
}

/// interpola entre duas cores (t: 0→1)
fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    egui::Color32::from_rgba_unmultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Sub-gêneros de um gênero principal, derivados do TEXTO do filme
/// (título + sinopse + tags) — não repetem outros gêneros principais.
/// Cada regra: (rótulo exibido, keywords normalizadas sem acento).
/// A primeira regra que der match vence (ordem = prioridade).
/// Sub-gêneros por gênero principal, separados por tipo de mídia.
/// `series=true` retorna regras específicas de séries (procedural,
/// sitcom, antologia, minissérie, telenovela...); `false` retorna as
/// de filmes. Curado a partir das taxonomias IMDb/TVDB.
fn sub_genre_rules_raw(
    main: &str,
    series: bool,
) -> &'static [(&'static str, &'static [&'static str])] {
    match main {
        "terror" => {
            if series {
                &[
                    ("Antológica", &["antologia", "anthology", "cada episodio", "casos", "standalone"]),
                    ("Possessão", &["possessao", "possession", "exorcismo", "demônio", "entidade", "maligno", "demons"]),
                    ("Culto", &["culto", "seita", "sect", "religião", "crenca", "fanatico", "grupo"]),
                    ("Slasher serial", &["slasher", "serial killer", "assassino", "protagonista", "sobrevive"]),
                    ("Maldição", &["maldicao", "curse", "feitiço", "bruxaria", "ritual", "heranca"]),
                    ("Sobrevivência", &["sobrevive", "sobrevivencia", "isolado", "trapped", "preso", "stranded"]),
                    ("Investigação paranormal", &["investigacao", "paranormal", "investigator", "caso", "equipes", "evidencia"]),
                    ("Sobrenatural", &["sobrenatural", "fantasma", "ghost", "demonio", "espirito", "paranormal", "alma"]),
                    ("Found footage", &["found footage", "filmagem", "camera na mao", "grave", "registro", "mockumentario"]),
                    ("Jogo mortal", &["jogo", "game", "prova", "desafio", "sobrevivencia", "predador", "caça", "arena"]),
                    ("Medieval/fantasma histórico", &["medieval", "periodo", "passado", "historico", "antigo", "castelo", "haunted"]),
                ]
            } else {
                &[
                    ("Slasher", &["slasher", "serial killer", "assassino serial", "facadas", "knife", "sobrevive a noite", "survive the night"]),
                    ("Sobrenatural", &["sobrenatural", "fantasma", "ghost", "demonio", "demon", "possessao", "exorcismo", "spirit", "haunting", "alma"]),
                    ("Psicológico", &["psicologico", "psychological", "psicopata", "psychopath", "trauma", "madness", "insanity", "paranoia", "delirio", "mente perturbada"]),
                    ("Zumbi", &["zumbi", "zombie", "infectad", "undead", "virus", "outbreak", "apocalipse", "mutante"]),
                    ("Vampiro", &["vampiro", "vampire", "dracula", "bloodsucker", "imortal", "dentes", "noite"]),
                    ("Tortura/Gore", &["tortura", "torture", "gore", "mutila", "massacre", "graphic", "sangue", "blood", "desmembr"]),
                    ("Casa assombrada", &["haunted", "assombrad", "mansao", "mansion", "propriedade", "house", "vizinhanca", "família assombrada"]),
                    ("Sobrevivência", &["sobrevive", "survive", "stranded", "ilha", "island", "naufrago", "captive", "preso", "abandonado"]),
                    ("Apocalipse", &["apocalipse", "apocalypse", "outbreak", "epidemia", "fim do mundo", "colapso", "virus"]),
                    ("Maldição", &["maldicao", "curse", "feitiço", "bruxaria", "maldicao", "ritual", "hex", "pagão"]),
                    ("Found footage", &["found footage", "filmagem", "camera na mao", "found-footage", "grave", "registro"]),
                    ("Monstros", &["monstro", "monster", "criatura", "creature", "bestia", "beast", "criaturas"]),
                    ("Clown", &["palhaco", "clown", "joker", "palhaçada", "circense", "festa"]),
                    ("Invasão domiciliar", &["invasao", "home invasion", "assalto", "arrombamento", "intruso", "portas"]),
                    ("Jogo mortal", &["jogo", "game", "prova", "desafio", "sobrevivencia", "predador", "caça"]),
                ]
            }
        }
        "acao" => {
            if series {
                &[
                    ("Equipe de elite", &["esquadrão", "equipe", "elite", "squad", "time", "unidade", "soldados", "grupo"]),
                    ("Agente secreto", &["agente", "spy", "espiao", "infiltracao", "missao", "identidade", "segredo"]),
                    ("Guerra", &["guerra", "soldado", "batalha", "militar", "combate", "exercito", "invasao"]),
                    ("Crime organizado", &["mafia", "crime organizado", "cartel", "familia", "trafico", "capo"]),
                    ("Operação", &["operacao", "missao", "resgate", "acao", "plano", "equipe", "objetivo"]),
                    ("Mercenários", &["mercenario", "soldado", "arma", "combate", "luta", "ex-militar", "pro"]),
                    ("Procedural de ação", &["procedural", "caso", "missao", "equipe", "investigacao"]),
                    ("Terrorismo", &["terrorismo", "terrorist", "atentado", "bomba", "resgate", "refem", "sequestro"]),
                    ("Guerra moderna", &["guerra", "soldado", "batalha", "militar", "combate", "exercito", "invasao", "iraque"]),
                    ("Ação urbana", &["favela", "rua", "gangue", "trafico", "morro", "comunidade", "policia", "favela"]),
                ]
            } else {
                &[
                    ("Policial", &["policial", "police", "detetive", "investigacao", "delegado", "fbi", "agente", "crime"]),
                    ("Guerra", &["guerra", "war", "batalha", "soldado", "militar", "exerciseito", "invasao", "combate", "exercito"]),
                    ("Perseguição", &["persegu", "chase", "fuga", "escape", "corrida", "atirar", "tiroteio", "gunfight", "explosao"]),
                    ("Vingança", &["vinganca", "revenge", "justiceiro", "rache", "vingar", "vingativo", "retalia"]),
                    ("Espionagem", &["espi", "spy", "agente secreto", "infiltra", "identidade", "segredo", "espiar"]),
                    ("Resgate", &["resgate", "kidnap", "sequestro", "resgatar", "refem", "procurad"]),
                    ("Armas", &["arma", "gun", "rifle", "explosivo", "bomba", "tiro", "municao", "atirador"]),
                    ("Herói", &["heroi", "hero", "super heroi", "justiceiro", "vigilante", "salvador", "protetor"]),
                    ("Mercenário", &["mercenario", "mercenary", "soldado", "luta", "combate", "exercito", "arma"]),
                    ("Tiroteio", &["tiroteio", "shootout", "atirar", "tiro", "bala", "perseguidor", "gunfight"]),
                    ("Ação aérea", &["aviao", "airplane", "helicoptero", "salto", "paraquedas", "nuvem", "voo"]),
                    ("Terrorismo", &["terrorismo", "terrorist", "atentado", "bomba", "sequestro", "resgate", "refem"]),
                    ("Cibercrime", &["hacker", "cyber", "computador", "digital", "virus", "rede", "internet", "sistema"]),
                    ("Guerra urbana", &["favela", "rua", "gangue", "trafico", "morro", "comunidade", "policia"]),
                ]
            }
        }
        "aventura" => {
            if series {
                &[
                    ("Antológica de aventura", &["antologia", "anthology", "aventura", "explorar", "jornada"]),
                    ("Sobrevivência", &["sobrevive", "sobrevivencia", "isolado", "stranded", "naufrago", "preso"]),
                    ("Exploração", &["explor", "expedicao", "jungle", "selva", "deserto", "montanha", "tesouro", "treasure"]),
                    ("Viagem", &["viagem", "journey", "road", "estrada", "turismo", "mundo", "rota", "peregrinacao"]),
                    ("Busca", &["busca", "procur", "encontr", "desaparecid", "resgatar", "salvar", "procurado"]),
                ]
            } else {
                &[
                    ("Exploração", &["explor", "expedicao", "jungle", "selva", "deserto", "montanha", "tesouro", "treasure", "mapa"]),
                    ("Sobrevivência", &["sobrevive", "stranded", "naufrago", "ilha", "naufragio", "perdido", "natureza", "isolado"]),
                    ("Mágico", &["magico", "magic", "reino", "dragao", "feiticeiro", "encantado", "fantasia", "bruxaria"]),
                    ("Viagem", &["viagem", "journey", "road", "estrada", "turismo", "mundo", "rota", "peregrinacao"]),
                    ("Animais", &["animal", "tigre", "leao", "cobra", "perigo", "safari", "selvagem", "natureza"]),
                    ("Busca", &["busca", "procur", "encontr", "desaparecid", "resgatar", "salvar", "procurado"]),
                    ("Piratas", &["pirata", "pirate", "navio", "barco", "mar", "oceano", "tesouro", "tripulacao"]),
                    ("Selva", &["selva", "jungle", "selvagem", "nativo", "tribo", "mata", "perigo", "natureza"]),
                    ("Templo", &["templo", "ruina", "ruínas", "antigo", "civilizacao", "arqueologo", "escavacao"]),
                    ("Marítima", &["mar", "ocean", "barco", "navio", "ilha", "tempestade", "naufragio"]),
                    ("Caverna", &["caverna", "cave", "mina", "subterraneo", "escuro", "profundidade", "labirinto"]),
                    ("Dinossauros", &["dinossauro", "dinosaur", "jurassic", "fossil", "pre-historico", "rex", "raptor"]),
                    ("Arqueologia", &["arqueolog", "escavacao", "ruina", "antigo", "civilizacao", "tumulo", "piramide"]),
                    ("Oceano profundo", &["oceano", "mar profundo", "mergulho", "submarino", "abismo", "fundo do mar"]),
                ]
            }
        }
        "animacao" => {
            if series {
                &[
                    ("Infantil", &["crianca", "kids", "familia", "bebe", "pequeno", "desenho", "brinquedo"]),
                    ("Aventura", &["aventura", "explorar", "viagem", "mundo", "busca", "procurar", "descoberta"]),
                    ("Super-herói", &["super heroi", "superhero", "heroi", "poderes", "salvar", "vigarista", "vilao"]),
                    ("Musical", &["musica", "song", "cancao", "danca", "cantando", "performance", "show"]),
                    ("Família", &["familia", "family", "pai", "mae", "filhos", "irmaos", "parentes", "lar"]),
                    ("Escola", &["escola", "school", "faculdade", "estudante", "aula", "professor", "universidade"]),
                    ("Prefeitura/comunidade", &["comunidade", "vizinhanca", "cidade", "bairro", "público", "servico", "municipal"]),
                ]
            } else {
                &[
                    ("Infantil", &["crianca", "child", "kids", "familia", "brinquedo", "desenho", "bebe", "pequeno"]),
                    ("Aventura", &["aventura", "journey", "viagem", "mundo", "busca", "procur", "explorar"]),
                    ("Musical", &["musica", "music", "song", "cancao", "danca", "cantando", "performance"]),
                    ("Escola", &["escola", "school", "faculdade", "estudante", "aula", "professor", "universidade"]),
                    ("Amizade", &["amigo", "friend", "amizade", "colega", "companheiro", "companheira", "parceria"]),
                    ("Família", &["familia", "family", "pai", "mae", "filhos", "irmaos", "parentes", "lar"]),
                    ("Super-herói", &["super heroi", "superhero", "heroi", "powers", "poderes", "vigarista", "salvar"]),
                    ("Fantasia", &["fantasma", "magico", "fada", "bruxa", "encantado", "sonho", "imaginacao"]),
                    ("Irmãos", &["irmao", "brothers", "siblings", "familia", "juntos", "protecao"]),
                    ("Animais", &["animal", "pet", "bichinho", "natureza", "selvagem", "criatura"]),
                    ("Espacial", &["espaco", "space", "alien", "planeta", "futuro", "nave", "universo"]),
                    ("Princesas", &["princesa", "princess", "castelo", "reino", "coroa", "conto de fadas", "encantado"]),
                    ("Dinossauros", &["dinossauro", "dinosaur", "jurassic", "fossil", "animais pre-historicos"]),
                    ("Vilões", &["vilao", "villain", "malvado", "inimigo", "antagonista", "desafio", "confronto"]),
                    ("Magia", &["magia", "mago", "feitico", "encantamento", "varinha", "bruxa", "fada"]),
                    ("Esporte", &["esporte", "futebol", "basquete", "corrida", "competicao", "treino", "campeao"]),
                ]
            }
        }
        "biografia" => {
            if series {
                &[
                    ("Drama biográfico", &["vida", "biografia", "historia", "personagem", "carreira", "ascensao"]),
                    ("Política", &["presidente", "politico", "governo", "lider", "eleicao", "revolucao", "ativista"]),
                    ("Música", &["cantor", "singer", "banda", "album", "turne", "tour", "voz", "musico"]),
                    ("Esportes", &["atleta", "esporte", "futebol", "olimpico", "campeao", "competicao", "boxeador"]),
                    ("Arte", &["artista", "pintor", "escritor", "ator", "atriz", "diretor", "cantora", "criador"]),
                    ("Ciência", &["cientista", "inventor", "descoberta", "pesquisa", "experimento", "fisico", "quimico"]),
                    ("Escritor", &["escritor", "autor", "livro", "romancista", "poeta", "literatura", "obra"]),
                    ("Realeza", &["rei", "rainha", "principe", "princesa", "coroa", "monarquia", "nobreza"]),
                    ("Líder", &["lider", "ativista", "direitos", "movimento", "revolucao", "mudanca", "inspiracao"]),
                    ("Culinária", &["chef", "cozinheiro", "restaurante", "comida", "gastronomia", "culinaria"]),
                    ("Vencedor", &["campeao", "vencedor", "sucesso", "triunfo", "superacao", "derrota"]),
                ]
            } else {
                &[
                    ("Música", &["cantor", "singer", "banda", "album", "turne", "tour", "voz", "musico", "artista"]),
                    ("Esportes", &["atleta", "esporte", "futebol", "olimpico", "campeao", "competicao", "boxeador", "nadador"]),
                    ("Política", &["presidente", "politico", "governo", "senador", "eleicao", "revolucao", "lider", "ativista"]),
                    ("Arte", &["artista", "pintor", "escritor", "filme", "ator", "atriz", "diretor", "cantora"]),
                    ("Ciência", &["cientista", "inventor", "descoberta", "pesquisa", "experimento", "fisico", "quimico"]),
                    ("Trajetória", &["infancia", "juventude", "ascensao", "carreira", "vida", "depoimento", "superacao"]),
                    ("Escritor", &["escritor", "autor", "livro", "romancista", "poeta", "literatura", "obra"]),
                    ("Líder", &["lider", "ativista", "direitos", "movimento", "revolucao", "mudanca", "inspiracao"]),
                    ("Culinária", &["chef", "cozinheiro", "restaurante", "comida", "gastronomia", "culinaria"]),
                    ("Realeza", &["rei", "rainha", "principe", "princesa", "coroa", "monarquia", "nobreza"]),
                    ("Inventor", &["inventor", "invencao", "patente", "criar", "prototipo", "engenheiro", "tecnologia"]),
                    ("Vencedor", &["campeao", "vencedor", "sucesso", "triunfo", "superacao", "derrota"]),
                ]
            }
        }
        "classico" => {
            if series {
                &[
                    ("Minissérie", &["miniserie", "mini serie", "limitada"]),
                    ("Antologia", &["antologia", "anthology", "cada episodio", "casos", "standalone"]),
                    ("Novela histórica", &["historico", "epoca", "passado", "reinado", "guerra", "periodo", "antigo"]),
                    ("Drama romântico", &["romance", "amor", "paixao", "casal", "relacao", "coracao", "desejo"]),
                    ("Suspense clássico", &["suspense", "misterio", "detetive", "investigacao", "caso", "segredo", "verdade"]),
                ]
            } else {
                &[
                    ("Film Noir", &["noir", "sombra", "crime", "detetive", "sombrio", "escuro", "detective"]),
                    ("Épico", &["epico", "epic", "guerra", "historia", "reinado", "reino", "imperio", "historico"]),
                    ("Romance", &["amor", "romance", "paixao", "casal", "coração", "desejo", "relacao"]),
                    ("Oeste", &["oeste", "west", "cowboy", "deserto", "fronteira", "colonial", "velho oeste"]),
                    ("Drama", &["drama", "vida", "emocao", "familia", "sociedade", "realidade", "drama"]),
                    ("Musical", &["musica", "song", "show", "teatro", "broadway", "palco", "musicais"]),
                    ("Terror", &["terror", "horror", "medo", "susto", "assustador", "pavor", "medonho"]),
                    ("Comédia", &["comedia", "funny", "engracado", "humor", "risada", "divertido", "leve"]),
                    ("Aventura", &["aventura", "explorar", "viagem", "descoberta", "jornada", "procurar", "mundo"]),
                    ("Guerra", &["guerra", "war", "batalha", "soldado", "combate", "exercito", "militar"]),
                    ("Terror gótico", &["gótico", "gothic", "castelo", "vitoriano", "manor", "sombra", "atmosfera"]),
                    ("Drama social", &["sociedade", "classe", "pobreza", "injustica", "realidade", "critica"]),
                ]
            }
        }
        "comedia" => {
            if series {
                &[
                    ("Sitcom", &["sitcom", "situacao", "humor", "casal", "familia", "vizinhanca", "workplace"]),
                    ("Workplace", &["trabalho", "escritorio", "chefe", "emprego", "colega", "empresa", "carreira"]),
                    ("Família disfuncional", &["familia", "disfuncional", "pais", "filhos", "parentes", "caos", "relacao"]),
                    ("Adolescente", &["adolescente", "escola", "teen", "juventude", "amigos", "rebelde", "colegio"]),
                    ("Paródia", &["parodia", "satira", "zoacao", "cliche", "engracado", "mock", "ridiculo"]),
                    ("Mockumentário", &["mockumentario", "documentario", "entrevista", "camera", "fake"]),
                    ("Single-camera", &["single camera", "single-camera", "caméra unica", "drama comico", "dramedy"]),
                    ("Teen drama", &["teen", "adolescente", "escola", "juventude", "high school", "colegio", "drama"]),
                    ("Workplace drama cômico", &["trabalho", "escritorio", "chefe", "emprego", "colega", "empresa", "dramedy"]),
                    ("Família sitcom", &["familia", "sitcom", "pais", "filhos", "parentes", "lar", "humor"]),
                ]
            } else {
                &[
                    ("Romântica", &["amor", "romance", "paixao", "casal", "noivo", "namoro", "cita", "encontro", "romcom"]),
                    ("Escola", &["escola", "school", "faculdade", "college", "universidade", "estudante", "prova", "aula"]),
                    ("Família", &["familia", "family", "pai", "mae", "filhos", "parentes", "irmaos", "lar"]),
                    ("Escritório", &["trabalho", "chefe", "escritorio", "emprego", "reuniao", "patrao", "colega", "corporativo"]),
                    ("Paródia/Sátira", &["parodia", "satira", "zoacao", "cliche", "ridiculo", "engracado", "mockery"]),
                    ("Amizade", &["amigo", "friend", "amizade", "colega", "companheiro", "turma", "grupo"]),
                    ("Festa", &["festa", "party", "balada", "noite", "boate", "encontro", "diversao"]),
                    ("Natal", &["natal", "christmas", "papai noel", "ceia", "presente", "inverno", "ferias"]),
                    ("Encrenca", &["encrenca", "confusao", "bagunca", "caos", "desastre", "problema", "desespero"]),
                    ("Adolescente", &["adolescente", "teenage", "young", "juventude", "escola", "rebelde", "turma"]),
                    ("Pet", &["cachorro", "dog", "gato", "cat", "animal", "pet", "bichinho", "fofo"]),
                    ("Slapstick", &["slapstick", "cair", "quebra", "torta", "porrada", "tropeço", "humor fisico"]),
                    ("Dark comedy", &["dark comedy", "comedia sombria", "negra", "satira sombria", "humor negro"]),
                    ("Mockumentário", &["mockumentario", "documentario", "entrevista", "camera", "fake"]),
                ]
            }
        }
        "crime" => {
            if series {
                &[
                    ("Procedural policial", &["policial", "detetive", "delegado", "caso", "investigacao", "crime", "procedural"]),
                    ("Família do crime", &["mafia", "familia", "crime organizado", "cartel", "trafico", "capo", "heranca"]),
                    ("Narcotráfico", &["narcotrafico", "drogas", "trafico", "cartel", "dealer", "cocaina", "fronteira"]),
                    ("Assassino em série", &["serial killer", "assassino", "homicidio", "perfil", "investigacao", "vitima"]),
                    ("Detetive", &["detetive", "detective", "investigador", "consulta", "caso", "procurar", "descobrir"]),
                    ("Roubo/Heist", &["roubo", "assalto", "heist", "ladr", "golpe", "plano", "dinheiro", "banco"]),
                    ("Juridico", &["advogado", "tribunal", "juiz", "lei", "caso", "julgamento", "direito"]),
                    ("Soap opera", &["soap", "novela", "drama", "familia", "relacao"]),
                    ("Crime organizado/família", &["mafia", "familia", "crime organizado", "cartel", "trafico", "capo", "heranca", "dinastia"]),
                    ("Detetive/consultor", &["detetive", "detective", "investigador", "consulta", "caso", "procurar", "descobrir", "consultor"]),
                ]
            } else {
                &[
                    ("Policial", &["policial", "detetive", "delegado", "investigador", "fbi", "police", "crime", "esquadrão"]),
                    ("Máfia", &["mafia", "gangster", "crime organizado", "cartel", "traficante", "trafico", "capo", "sindicato"]),
                    ("Sequestro", &["sequestro", "kidnap", "refem", "resgate", "cativeiro", "resgatar", "preso", "reféns"]),
                    ("Roubo/Heist", &["assalto", "roubo", "heist", "ladr", "furto", "dinheiro", "banco", "golpe"]),
                    ("Corrupção", &["corrup", "suborno", "propina", "desonesto", "trapace", "fraude", "ilegal"]),
                    ("Assassinato", &["assassinato", "homicidio", "matar", "morto", "cadaver", "veneno", "serial killer"]),
                    ("Droga", &["droga", "narcotico", "trafico", "cocaina", "dealer", "cartel", "entorpecente"]),
                    ("Conspiração", &["conspiracao", "segredo", "plano", "golpe", "trai", "oculto", "esquema"]),
                    ("Julgamento", &["juiz", "tribunal", "julgamento", "corte", "advogado", "lei", "sentenca"]),
                    ("Vingança", &["vinganca", "revenge", "justiceiro", "rache", "vingar", "retalia", "vingativo"]),
                    ("Desaparecido", &["desaparecido", "missing", "sumiu", "procurad", "encontr", "sequestro", "resgatar"]),
                    ("Crime financeiro", &["fraude", "financas", "dinheiro", "banco", "golpe", "investimento", "lavagem"]),
                    ("Hacker", &["hacker", "hacking", "computador", "digital", "internet", "programa", "dados", "ciber"]),
                    ("Prisão", &["prisao", "prison", "cadeia", "preso", "fuga", "fugitivo", "carcere", "inocente"]),
                ]
            }
        }
        "documentario" => {
            if series {
                &[
                    ("Natureza", &["natureza", "animal", "wildlife", "planeta", "oceano", "selva", "marinho", "fauna"]),
                    ("True crime", &["true crime", "crime real", "serial killer", "caso", "investigacao", "policia", "vitima"]),
                    ("História", &["historia", "history", "antigo", "civilizacao", "guerra", "século", "passado", "era"]),
                    ("Ciência", &["ciencia", "cientifico", "experimento", "pesquisa", "tecnologia", "nasa", "espaco", "inovacao"]),
                    ("Sociedade", &["sociedade", "cultura", "povo", "comunidade", "tradicao", "costumes", "urbanizacao"]),
                    ("Docuseries", &["docuseries", "investigacao", "documental"]),
                    ("Reality", &["reality", "competicao", "participante", "desafio", "programa"]),
                ]
            } else {
                &[
                    ("Natureza", &["natureza", "animal", "wildlife", "planeta", "terra", "oceano", "marinho", "selva", "mar"]),
                    ("História", &["historia", "history", "antigo", "civilizacao", "guerra", "era", "século", "passado"]),
                    ("Música", &["banda", "cantor", "making of", "bastidores", "musical", "album", "artista"]),
                    ("Sociedade", &["sociedade", "povo", "cultura", "comunidade", "tradicao", "costumes", "povo"]),
                    ("Esporte", &["esporte", "futebol", "atleta", "competicao", "olimpiada", "time", "campeonato"]),
                    ("Tecnologia", &["tecnologia", "cientifico", "espaco", "nasa", "experimento", "inovacao", "digital"]),
                    ("True crime", &["crime real", "true crime", "serial killer", "caso", "investigacao", "policia", "vitima"]),
                    ("Espaço", &["espaco", "space", "nasa", "universo", "planeta", "astronomia", "estrelas", "cosmos"]),
                    ("Comida", &["comida", "food", "culinaria", "receita", "gastronomia", "chef", "cozinha"]),
                    ("Viagem", &["viagem", "travel", "mundo", "pais", "cultura", "explorar", "turismo"]),
                    ("Desastre", &["terremoto", "furacao", "tsunami", "desastre", "catastrofe", "enchente", "seca"]),
                    ("Meio ambiente", &["meio ambiente", "ecologia", "poluicao", "clima", "sustentabilidade", "planeta"]),
                ]
            }
        }
        "drama" => {
            if series {
                &[
                    ("Jurídico", &["advogado", "tribunal", "juiz", "lei", "caso", "julgamento", "direito"]),
                    ("Médico/Hospital", &["medico", "hospital", "enfermagem", "paciente", "cirurgia", "emergencia", "vida"]),
                    ("Política", &["politica", "governo", "eleicao", "senador", "presidente", "campanha", "poder"]),
                    ("Família", &["familia", "parentes", "filhos", "pais", "irmaos", "lar", "relacao", "divorcio"]),
                    ("Trauma", &["trauma", "passado", "ferida", "memoria", "abuso", "violencia", "dor"]),
                    ("Crescimento", &["crescimento", "mudar", "transformacao", "evoluir", "descoberta", "identidade"]),
                    ("Soap opera", &["soap", "novela", "drama", "familia", "relacao"]),
                    ("Minissérie", &["miniserie", "mini serie", "limitada"]),
                    ("Workplace", &["trabalho", "escritorio", "chefe", "emprego", "colega", "empresa", "carreira", "escritorio"]),
                    ("Teen drama", &["teen", "adolescente", "escola", "juventude", "high school", "colegio", "drama"]),
                    ("Político", &["politica", "governo", "eleicao", "senador", "presidente", "campanha", "poder", "capitolio"]),
                    ("Médico", &["medico", "hospital", "enfermagem", "paciente", "cirurgia", "emergencia", "vida", "plantao"]),
                ]
            } else {
                &[
                    ("Família", &["familia", "family", "filhos", "pai", "mae", "parentes", "divorcio", "casamento", "lar"]),
                    ("Doença", &["cancer", "doenca", "hospital", "doente", "terminal", "enferm", "alzheimer", "saude", "medico"]),
                    ("Social", &["sociedade", "pobreza", "desigualdade", "racismo", "preconceito", "politica", "injustica", "injustiça"]),
                    ("Amor", &["amor", "romance", "paixao", "relacao", "casal", "separacao", "reconciliacao", "coracao"]),
                    ("Perda/Luto", &["morte", "luto", "perda", "morreu", "falecimento", "ausencia", "saudade", "luto"]),
                    ("Superação", &["superacao", "vencer", "conquista", "dificuldade", "luta", "forca", "esperanca", "superar"]),
                    ("Escola", &["escola", "estudante", "universidade", "professor", "bullying", "adolescente", "juventude"]),
                    ("Trabalho", &["trabalho", "emprego", "desemprego", "chefe", "escritorio", "carreira", "economia"]),
                    ("Adolescência", &["adolescente", "teenager", "juventude", "escola", "rebelde", "descoberta", "identidade"]),
                    ("Fé", &["fe", "religiao", "deus", "igreja", "espirito", "milagre", "crenca", "divino"]),
                    ("Guerra", &["guerra", "war", "soldado", "batalha", "posguerra", "trauma", "conflito"]),
                    ("Trauma", &["trauma", "passado", "ferida", "memoria", "abuso", "violencia", "dor", "superacao"]),
                    ("Abuso", &["abuso", "violencia", "agressao", "maltrato", "domestico", "traumatizante", "vítima"]),
                    ("Redenção", &["redencao", "perdao", "salvar", "mudar", "transformacao", "nova vida", "esperanca"]),
                ]
            }
        }
        "esporte" => {
            if series {
                &[
                    ("Futebol", &["futebol", "soccer", "time", "partida", "gol", "campeonato", "estadio", "liga"]),
                    ("Basquete", &["basquete", "basketball", "nba", "cesta", "quadra", "arremesso"]),
                    ("Corrida", &["corrida", "race", "carro", "formula", "piloto", "velocidade", "automovel", "torneio"]),
                    ("Lutas", &["boxe", "mma", "ufc", "luta", "ringue", "lutador", "nocautear", "campeao"]),
                    ("Rivalidade", &["rival", "rivalidade", "competicao", "duelo", "vencer", "derrota", "orgulho"]),
                    ("Treinamento", &["treino", "treinador", "coach", "preparacao", "disciplina", "equipe", "mentoria"]),
                    ("Docuseries esportiva", &["docuseries", "atleta", "documental"]),
                ]
            } else {
                &[
                    ("Futebol", &["futebol", "soccer", "fifa", "time", "partida", "gol", "campeonato", "estadio", "bola"]),
                    ("Basquete", &["basquete", "basketball", "nba", "cesta", "quadra", "arremesso"]),
                    ("Corrida", &["corrida", "race", "carro", "formula", "motocicleta", "nascar", "piloto", "velocidade", "automovel"]),
                    ("Luta", &["boxe", "luta", "mma", "ufc", "lutas", "ringue", "nocautear", "lutador"]),
                    ("Olimpíada", &["olimpiada", "olympic", "atleta", "medalha", "competidor", "treino", "competicao"]),
                    ("Treinador", &["treinador", "coach", "time", "equipa", "lider", "estrategia", "mentor"]),
                    ("Surf", &["surf", "onda", "praia", "oceano", "prancha", "competicao", "mar"]),
                    ("Basquete de rua", &["streetball", "rua", "urbano", "amador", "basquete", "guerra"]),
                    ("Patinação", &["patins", "skate", "patinacao", "artistico", "treino", "competicao"]),
                    ("Tênis", &["tenis", "tennis", "raquete", "quadra", "wimbledon", "atp", "set"]),
                    ("Vôlei", &["volei", "volleyball", "rede", "quadra", "pancada", "saque", "set"]),
                    ("Golfe", &["golfe", "golf", "buraco", "campo", "hole", "tacada", "torneio"]),
                    ("Esporte extremo", &["extremo", "extreme", "skate", "surf", "bmx", "rampa", "perigo", "adrenalina"]),
                    ("Maratona", &["maratona", "corrida", "longa distancia", "atleta", "treino", "resistencia", "prova"]),
                    ("Futebol americano", &["futebol americano", "nfl", "super bowl", "touchdown", "quarterback", "campus"]),
                    ("Sinuca", &["sinuca", "pool", "bilhar", "taco", "mesa", "bola", "torneio"]),
                ]
            }
        }
        "familia" => {
            if series {
                &[
                    ("Infantil", &["crianca", "kids", "familia", "bebe", "desenho", "brinquedo", "pequeno"]),
                    ("Educativo", &["educativo", "aprendizado", "escola", "conhecimento", "ensino", "lição", "descobrir"]),
                    ("Pets", &["cachorro", "dog", "gato", "cat", "animal", "pet", "bichinho", "estimacao"]),
                    ("Aventura", &["aventura", "parque", "explorar", "procurar", "mapa", "esconde", "jornada"]),
                    ("Avós", &["avos", "avô", "avó", "neto", "vovó", "vovô", "intergeracional", "sabedoria"]),
                    ("Kids animado", &["crianca", "kids", "infantil", "desenho", "bebe", "pequeno", "educativo"]),
                    ("Férias", &["ferias", "vacation", "viagem", "resort", "praia", "playa", "hotel", "cruzeiro", "descanso"]),
                    ("Reunião", &["reuniao", "encontro", "familia", "almoco", "jantar", "aniversario", "celebracao"]),
                    ("Divórcio/recomposição", &["divorcio", "separacao", "novo casamento", "enteados", "recompor", "familia"]),
                    ("Irmãos", &["irmao", "irma", "siblings", "irmãos", "familia", "conflito", "uniao"]),
                ]
            } else {
                &[
                    ("Férias", &["ferias", "vacation", "viagem", "resort", "praia", "playa", "hotel", "cruzeiro", "descanso"]),
                    ("Amizade", &["amigo", "friend", "amizade", "crianca", "crianças", "colega", "vizinho", "companheiro"]),
                    ("Aventura", &["aventura", "parque", "explorar", "procurado", "mapa", "esconde", "procurar"]),
                    ("Pet", &["cachorro", "dog", "gato", "cat", "animal", "pet", "bichinho", "fofo", "estimacao"]),
                    ("Natal", &["natal", "christmas", "papai noel", "ceia", "presente", "inverno", "magia"]),
                    ("Reunião", &["reuniao", "encontro", "familia", "almoco", "jantar", "aniversario", "celebracao"]),
                    ("Divórcio", &["divorcio", "separacao", "novo casamento", "enteados", "recompor", "familia"]),
                    ("Escola", &["escola", "professor", "aluno", "aula", "estudo", "aprendizado", "colega"]),
                    ("Adoção", &["adocao", "orfao", "abrigo", "novo lar", "familia", "protecao", "amor"]),
                    ("Avós", &["avos", "avô", "avó", "neto", "vovó", "vovô", "intergeracional"]),
                    ("Irmãos", &["irmao", "irma", "siblings", "irmãos", "familia", "conflito", "uniao"]),
                    ("Halloween", &["halloween", "dia das bruxas", "fantasia", "doces", "monstro", "noite"]),
                ]
            }
        }
        "fantasia" => {
            if series {
                &[
                    ("Magia", &["magia", "mago", "feitico", "bruxaria", "encantamento", "harry potter", "varinha"]),
                    ("Mitologia", &["mito", "mitologia", "deus", "divindade", "gods", "olympus", "antigo"]),
                    ("Medieval", &["medieval", "castelo", "reino", "cavaleiro", "espada", "nobreza", "trono"]),
                    ("Dragões", &["dragao", "dragon", "fogo", "asas", "reptil", "fantastico", "besta"]),
                    ("Fadas", &["fada", "fairy", "encantado", "magico", "reino", "natureza", "pequeno"]),
                ]
            } else {
                &[
                    ("Mágico", &["mago", "magica", "magic", "feiticeiro", "wizard", "harry potter", "varinha", "encantamento", "bruxaria"]),
                    ("Dragão", &["dragao", "dragon", "asas", "voar", "fogo", "reptil", "escamas", "besta"]),
                    ("Reino", &["reino", "kingdom", "principe", "princesa", "castelo", "trono", "coroa", "nobreza"]),
                    ("Mitologia", &["mito", "mitologia", "deus", "goddess", "olympus", "divindade", "creature", "antigo"]),
                    ("Contos de fadas", &["conto", "fairy", "bruxa", "fada", "anões", "gnomo", "encantado", "magia"]),
                    ("Adolescentes", &["adolescente", "jovem", "escola", "amigo", "destino", "profecia", "destino"]),
                    ("Animais", &["animal", "criatura", "fantastico", "natureza", "selvagem", "mago", "encantado"]),
                    ("Mundo paralelo", &["mundo paralelo", "dimensao", "portal", "outro mundo", "reino", "magia", "transicao"]),
                    ("Troll", &["troll", "gnomo", "duende", "criatura", "mito", "folclore", "encantado"]),
                    ("Unicórnio", &["unicornio", "unicorn", "chifre", "magico", "encantado", "lenda", "criatura"]),
                    ("Espadas", &["espada", "sword", "lamina", "guerreiro", "luta", "combate", "armadura"]),
                    ("Feitiços", &["feitico", "spell", "magia", "encantamento", "bruxaria", "ritual", "feitiçaria"]),
                    ("Caçador de bruxas", &["cacador", "bruxa", "witch", "exorcismo", "maldicao", "magia negra"]),
                    ("Quest épica", &["quest", "jornada", "destino", "profecia", "busca", "aventura", "missao"]),
                ]
            }
        }
        "ficcao" => {
            if series {
                &[
                    ("Filosófica", &["filosofia", "vida", "existencia", "consciencia", "realidade", "mente", "alma", "significado"]),
                    ("Distopia", &["distopia", "futuro", "sociedade", "opressao", "controle", "utopia", "regime"]),
                    ("Utopia", &["utopia", "sociedade perfeita", "ideal", "harmonia", "paraíso", "comunidade", "ordem"]),
                    ("Realidade virtual", &["virtual", "simulacao", "programa", "realidade", "matrix", "codigo", "mundo"]),
                    ("Paranormal", &["paranormal", "sobrenatural", "fantasma", "espirito", "alma", "misterio", "medo"]),
                    ("Apocalipse", &["apocalipse", "fim do mundo", "destruicao", "catastrofe", "colapso", "extincao", "caos", "desastre"]),
                    ("Mutação", &["mutacao", "mutante", "transformacao", "cambio", "evolucao", "criatura"]),
                    ("Simulação", &["simulacao", "virtual", "realidade virtual", "matrix", "programa", "codigo", "mundo digital"]),
                    ("Sociedade", &["sociedade", "cidade", "comunidade", "gente", "povo", "mundo", "coletivo"]),
                ]
            } else {
                &[
                    ("Distopia", &["distopia", "futuro", "apocalipse", "sociedade", "regime", "opressao", "utopia", "controle", "tirania"]),
                    ("Romance", &["amor", "romance", "paixao", "casal", "relacao", "coracao", "desejo"]),
                    ("Filosófica", &["vida", "existencia", "consciencia", "realidade", "mente", "alma", "significado", "proposito"]),
                    ("Viagem", &["viagem", "journey", "espaco", "mundos", "dimensao", "portal", "transicao", "outro"]),
                    ("Tempo", &["tempo", "passado", "futuro", "anos", "memoria", "nostalgia", "regresso", "retorno"]),
                    ("Sociedade", &["sociedade", "cidade", "comunidade", "gente", "povo", "mundo", "coletivo"]),
                    ("Apocalipse", &["apocalipse", "fim do mundo", "destruicao", "catastrofe", "colapso", "extincao", "caos"]),
                    ("Espiritual", &["espirito", "alma", "fe", "religiao", "divino", "milagre", "transcendental"]),
                    ("Mutação", &["mutacao", "mutante", "transformacao", "cambio", "evolucao", "criatura"]),
                    ("Utopia", &["utopia", "sociedade perfeita", "paraíso", "ideal", "harmonia", "comunidade"]),
                    ("Realidade alternativa", &["realidade alternativa", "universo paralelo", "e se", "hipotese", "outro mundo", "alternativo"]),
                    ("Clone", &["clone", "copia", "duplicata", "identico", "replica", "genetica", "sombra"]),
                    ("IA", &["ia", "inteligencia artificial", "robô", "robo", "android", "computador", "sistema"]),
                    ("Simulação", &["simulacao", "virtual", "realidade virtual", "matrix", "programa", "codigo", "sistema"]),
                ]
            }
        }
        "ficcao cientifica" => {
            if series {
                &[
                    ("Espaço", &["espaco", "nave", "planeta", "astronauta", "universo", "futuro", "sistema solar"]),
                    ("Distopia", &["distopia", "futuro", "sociedade", "opressao", "controle", "regime", "tirania"]),
                    ("Viagem temporal", &["tempo", "time travel", "passado", "futuro", "paradoxo", "linha do tempo", "anos"]),
                    ("Alienígenas", &["alien", "extraterrestre", "invasao", "visitante", "criatura", "planeta", "desconhecido"]),
                    ("Cyberpunk", &["cyberpunk", "neon", "tecnologia", "hacker", "rua", "futuro", "digital"]),
                    ("Inteligência artificial", &["ia", "inteligencia artificial", "robo", "android", "sistema", "computador", "maquina"]),
                    ("Antologia sci-fi", &["antologia", "anthology", "futuro", "alien", "cada episodio", "casos"]),
                    ("Espaço opera", &["espaco", "nave", "frota", "planeta", "imperio", "galaxia", "universo", "sistema solar"]),
                    ("Apocalipse/zumbi", &["apocalipse", "zumbi", "infectado", "virus", "fim do mundo", "sobrevivencia", "colonia"]),
                ]
            } else {
                &[
                    ("Espaço", &["espaco", "space", "nasa", "planeta", "marte", "astronauta", "alien", "nave", "estrelas", "universo"]),
                    ("Tecnologia", &["inteligencia artificial", "robo", "cyber", "computador", "tecnologia", "android", "ia", "sistema", "digital"]),
                    ("Tempo", &["tempo", "time travel", "passado", "futuro", "paradoxo", "viajar no tempo", "anos", "regresso"]),
                    ("Apocalipse", &["apocalipse", "fim do mundo", "destruicao", "catastrofe", "colapso", "extincao", "caos", "desastre"]),
                    ("Alien", &["alien", "extraterrestre", "invasao", "visitante", "servidor", "criatura", "marte", "planeta"]),
                    ("Distopia", &["distopia", "futuro", "sociedade", "regime", "controle", "opressao", "utopia", "tirania"]),
                    ("Viagem", &["viagem", "journey", "explorar", "mundo", "planeta", "sistema", "espaco", "estrelas"]),
                    ("Robôs", &["robo", "android", "ia", "inteligencia", "maquina", "automat", "sistema", "computador"]),
                    ("Mutação", &["mutacao", "mutante", "transformacao", "evolucao", "criatura", "experimento", "genetica"]),
                    ("Sobrevivência", &["sobrevive", "stranded", "ilha", "isolado", "naufrago", "cativeiro", "preso", "abandonado"]),
                    ("Cyberpunk", &["cyberpunk", "neon", "distopia", "tecnologia", "rua", "hacker", "futuro sombrio"]),
                    ("Primeira contato", &["primeiro contato", "alien", "extraterrestre", "comunicacao", "sinal", "visita", "desconhecido"]),
                    ("Colonização espacial", &["colonizacao", "colonizar", "planeta", "habitar", "terra nova", "estabelecer", "fronteira"]),
                    ("Simulação", &["simulacao", "virtual", "programa", "matrix", "realidade", "codigo", "mundo digital"]),
                    ("Viagem interestelar", &["interestelar", "estrela", "viagem espacial", "nave", "distancia", "velocidade", "cosmos"]),
                ]
            }
        }
        "faroeste" => {
            if series {
                &[
                    ("Pistoleiros", &["pistoleiro", "cowboy", "duelo", "atirador", "tiro", "oeste", "revolver"]),
                    ("Ranch", &["ranch", "fazenda", "gado", "terra", "propriedade", "cattle", "range"]),
                    ("Justiça", &["justica", "lei", "juiz", "tribunal", "culpado", "inocente", "crime", "lei"]),
                    ("Nativos", &["indio", "nativo", "tribo", "reserva", "guerra", "ancestral", "tradicao", "terra"]),
                    ("Fuga", &["fuga", "escape", "perseguicao", "procurado", "wanted", "caçada", "fugir"]),
                    ("Lenda", &["lenda", "folclore", "mito", "historia", "baseado em", "fatos", "verdade"]),
                    ("Travessia", &["travessia", "fronteira", "deserto", "estrada", "viagem", "rota", "jornada"]),
                    ("Bando", &["bando", "gangue", "quadrilha", "ladr", "roubo", "crime", "outlaw"]),
                    ("Pioneiros", &["pioneiro", "desbravador", "fronteira", "colonizacao", "terra", "primeiro"]),
                    ("Mineração", &["mineracao", "ouro", "mina", "garimpo", "jazida", "prospecto"]),
                ]
            } else {
                &[
                    ("Pistoleiro", &["pistola", "cowboy", "duelo", "sheriff", "bandido", "revolver", "saloons", "tiro", "atirar"]),
                    ("Revanche", &["vinganca", "revenge", "justiceiro", "ranch", "fazenda", "gado", "terra", "propriedade"]),
                    ("Justiça", &["justica", "lei", "juiz", "tribunal", "culpado", "inocente", "crime", "lei"]),
                    ("Índios", &["indio", "nativo", "tribo", "reserva", "guerra", "terra", "ancestral", "tradicao"]),
                    ("Fuga", &["fuga", "escape", "perseguicao", "procurado", "wanted", "caçada", "fugir", "procurar"]),
                    ("Lenda", &["lenda", "folclore", "mito", "historia", "baseado em", "fatos", "verdade"]),
                    ("Travessia", &["travessia", "fronteira", "deserto", "estrada", "viagem", "rota", "jornada"]),
                    ("Bando", &["bando", "gangue", "quadrilha", "ladr", "roubo", "crime", "outlaw"]),
                    ("Mineração", &["mineracao", "ouro", "mina", "garimpo", "jazida", "prospecto"]),
                    ("Pioneiros", &["pioneiro", "desbravador", "fronteira", "colonizacao", "terra", "primeiro"]),
                    ("Ferrovia", &["ferrovia", "trem", "railroad", "estacao", "linha", "trilho", "locomotiva"]),
                ]
            }
        }
        "guerra" => {
            if series {
                &[
                    ("Segunda Guerra", &["segunda guerra", "ww2", "wwii", "nazista", "hitler", "1944", "1945", "alemao"]),
                    ("Vietnã", &["vietna", "vietnam", "guerra do vietna", "napalm", "selva", "jungles"]),
                    ("Espionagem", &["espi", "spy", "agente", "segredo", "identidade", "missao", "infiltracao"]),
                    ("Prisioneiros", &["prisioneiro", "campo", "capturado", "resgate", "preso", "cativeiro", "concentracao"]),
                    ("Guerra moderna", &["guerra moderna", "iraque", "afeganistao", "terrorismo", "soldado", "contemporaneo"]),
                    ("Resistência", &["resistencia", "partisao", "guerrilha", "oposicao", "luta", "liberdade", "rebeliao"]),
                    ("Retorno", &["retorno", "volta", "civis", "posguerra", "reintegracao", "ajuste", "memoria"]),
                    ("Tática", &["tatica", "estrategia", "plano", "comando", "operacao", "missao", "combate"]),
                    ("Veteranos", &["veterano", "retorno", "pos-guerra", "ajuste", "memoria", "trauma", "civil"]),
                    ("Humanitário", &["ajuda", "humanitario", "refugiado", "salvar", "medico", "cruz vermelha", "socorro"]),
                ]
            } else {
                &[
                    ("Segunda Guerra", &["segunda guerra", "ww2", "wwii", "nazista", "hitler", "1944", "1945", "alemao", "holocausto"]),
                    ("Vietnã", &["vietna", "vietnam", "guerra do vietna", "napalm", "selva", "selva", "jungles"]),
                    ("Prisioneiro", &["prisioneiro", "prisioneiros", "campo", "capturado", "resgate", "preso", "cativeiro", "concentracao"]),
                    ("Resistência", &["resistencia", "partisao", "guerrilha", "oposicao", "luta", "liberdade", "rebeliao"]),
                    ("Espionagem", &["espi", "spy", "agente", "segredo", "identidade", "missao", "infiltra", "espiar"]),
                    ("Humanitário", &["ajuda", "humanitario", "refugiado", "salvar", "medico", "cruz vermelha", "socorro"]),
                    ("Sobrevivência", &["sobrevive", "trincheira", "campo de batalha", "batalha", "combatente", "militar"]),
                    ("Irmãos de armas", &["irmaos", "companheiros", "soldados", "equipe", "união", "protecao", "confiança"]),
                    ("Retorno", &["retorno", "volta", "civis", "posguerra", "reintegracao", "ajuste", "memoria"]),
                    ("Tática", &["tatica", "estrategia", "plano", "comando", "operacao", "missao", "combate"]),
                    ("Guerra civil", &["guerra civil", "rebeldes", "revolucao", "interno", "faccoes", "conflito interno"]),
                    ("Veteranos", &["veterano", "retorno", "pos-guerra", "ajuste", "memoria", "trauma", "civil"]),
                ]
            }
        }
        "historia" => {
            if series {
                &[
                    ("Período histórico", &["periodo", "historico", "seculo", "epoca", "passado", "antigo", "medieval"]),
                    ("Realeza/poder", &["rei", "rainha", "principe", "princesa", "coroa", "trono", "nobreza", "corte"]),
                    ("Guerra histórica", &["guerra", "batalha", "invasao", "conquista", "império", "revolucao", "luta"]),
                    ("Biografia histórica", &["vida", "biografia", "personagem", "historico", "lider", "figura", "real"]),
                    ("Revolução", &["revolucao", "rebeldia", "revolta", "luta", "povo", "mudanca", "regime"]),
                    ("Antiguidade", &["antigo", "antiguidade", "egito", "roma", "grego", "mesopotamia", "babilonia", "viking"]),
                    ("Medieval", &["medieval", "idade media", "castelo", "cavaleiro", "nobreza", "feudal", "reino"]),
                    ("Séculos XIX/XX", &["seculo xix", "seculo xx", "victoriano", "vitoriano", "industrial", "ditadura", "regime", "anos"]),
                    ("Exploradores", &["explorador", "descoberta", "expedicao", "conquista", "navegacao", "territorio", "novo mundo"]),
                    ("Piratas", &["pirata", "corsario", "navio", "caribe", "tesouro", "ocean", "aventura"]),
                ]
            } else {
                &[
                    ("Antiguidade", &["antigo", "antiguidade", "egito", "roma", "grego", "mesopotamia", "babilonia", "viking"]),
                    ("Medieval", &["medieval", "idade media", "castelo", "cavaleiro", "nobreza", "feudal", "reino"]),
                    ("Renascimento", &["renascimento", "florenca", "renascentista", "artes", "corte", "italia", "século"]),
                    ("Século XIX", &["seculo xix", "victoriano", "vitoriano", "industrial", "império", "colonial", "guerra civil"]),
                    ("Século XX", &["seculo xx", "guerra", "revolucao", "ditadura", "regime", "anos", "historico"]),
                    ("Realeza", &["rei", "rainha", "principe", "princesa", "coroa", "trono", "nobreza", "corte", "monarquia"]),
                    ("Exploradores", &["explorador", "descoberta", "expedicao", "conquista", "navegacao", "territorio", "novo mundo"]),
                    ("Revolução", &["revolucao", "rebeldia", "revolta", "luta", "povo", "mudanca", "regime", "independencia"]),
                    ("Guerra histórica", &["guerra", "batalha", "invasao", "conquista", "historico", "militar", "epoca"]),
                    ("Biografia histórica", &["vida", "biografia", "personagem", "historico", "lider", "figura", "real", "baseado"]),
                    ("Documentário histórico", &["documentario", "historico", "fatos", "arquivo", "reconstituicao", "real", "verdade"]),
                    ("Piratas", &["pirata", "corsario", "navio", "caribe", "tesouro", "ocean", "aventura"]),
                ]
            }
        }
        "misterio" => {
            if series {
                &[
                    ("Detetive clássico", &["detetive", "detective", "clássico", "classic", "holmes", "investigacao", "caso"]),
                    ("Caso policial", &["policial", "delegado", "crime", "investigacao", "procedural", "equipe"]),
                    ("Legado", &["legado", "passado", "antigo", "historico", "origem", "segredo", "familia"]),
                    ("Oculto", &["oculto", "escondido", "segredo", "verdade", "mentira", "conspiracao", "sombra"]),
                    ("Sobrenatural", &["sobrenatural", "fantasma", "demonio", "espirito", "paranormal", "psiquico", "alma"]),
                    ("Antologia", &["antologia", "anthology", "cada episodio", "casos", "standalone", "misterio"]),
                    ("Legal", &["advogado", "tribunal", "juiz", "lei", "caso", "julgamento", "direito", "advogado"]),
                ]
            } else {
                &[
                    ("Assassinato", &["assassinato", "homicidio", "desaparecido", "missing", "cadaver", "corpo", "morto", "vitima"]),
                    ("Enigma", &["enigma", "segredo", "clue", "pista", "misterio", "mystery", "riddle", "caso", "enigma"]),
                    ("Policial", &["policial", "detetive", "investigacao", "delegado", "crime", "esquadrão", "fbi"]),
                    ("Desaparecido", &["desaparecido", "missing", "sumiu", "procurad", "encontr", "sequestro", "resgatar", "sumico"]),
                    ("Sobrenatural", &["sobrenatural", "fantasma", "demonio", "espirito", "paranormal", "psiquico", "alma"]),
                    ("Conspiração", &["conspiracao", "segredo", "governo", "oculto", "verdade", "mentira", "esquema"]),
                    ("Maldição", &["maldicao", "curse", "feitiço", "bruxaria", "magia", "ritual", "maldicao"]),
                    ("Investigação", &["investigacao", "investigar", "procurar", "descobrir", "verdade", "evidencia", "prova"]),
                    ("Criminoso", &["criminoso", "ladr", "trapace", "golpista", "mentiroso", "falso", "enganar"]),
                    ("Legado", &["legado", "passado", "antigo", "misterio", "historico", "origem", "raiz"]),
                    ("Falso culpado", &["culpado", "inocente", "frame", "armadilha", "falso", "suspeita", "prova falsa"]),
                    ("Traição", &["traicao", "betrayal", "segredo", "mentira", "inocente", "suspeita", "desonesto"]),
                ]
            }
        }
        "musical" => {
            if series {
                &[
                    ("Broadway", &["broadway", "teatro", "stage", "palco", "musical", "show", "performance"]),
                    ("Biografia musical", &["cantor", "singer", "banda", "vida", "carreira", "ascensao", "musico", "biografia"]),
                    ("Dança", &["danca", "dance", "ballet", "coreografia", "movimento", "ritmo", "expressao"]),
                    ("Jazz", &["jazz", "blues", "saxofone", "improviso", "musica classica", "cantora", "voz"]),
                    ("Televisão", &["tv", "televisao", "programa", "canal", "audiencia", "series"]),
                    ("Rock", &["rock", "guitarra", "banda", "turne", "tour", "concerto", "lenda", "rocker"]),
                    ("Ópera", &["opera", "tenor", "soprano", "orquestra", "clássico", "classica", "teatro"]),
                    ("Hip-hop", &["hip hop", "rap", "mc", "street", "urbano", "flow", "letra"]),
                    ("Pop", &["pop", "pop music", "danca", "hit", "radio", "famoso", "perform"]),
                    ("Gospel", &["gospel", "igreja", "religioso", "fe", "canto", "coral", "espiritual"]),
                ]
            } else {
                &[
                    ("Broadway", &["broadway", "teatro", "stage", "show", "musical", "palco", "musicais"]),
                    ("Rock", &["rock", "guitarra", "banda", "turne", "tour", "concerto", "lenda", "rocker"]),
                    ("Infantil", &["disney", "familia", "criancas", "animação", "desenho", "magico", "infantil"]),
                    ("Biográfico", &["cantor", "singer", "banda", "vida", "ascensao", "carreira", "musico", "biografia"]),
                    ("Dança", &["danca", "dance", "ballet", "coreografia", "perform", "coreografo"]),
                    ("Televisão", &["tv", "televisao", "serie", "programa", "canal", "audiencia"]),
                    ("Jazz", &["jazz", "blues", "cantora", "saxofone", "improviso", "musica classica"]),
                    ("Ópera", &["opera", "tenor", "soprano", "orquestra", "clássico", "classica", "teatro"]),
                    ("Funk", &["funk", "soul", "disco", "aniversario", "festa", "musica", "perform"]),
                    ("Turnê", &["turne", "tour", "concerto", "espetaculo", "palco", "plateia", "musica"]),
                    ("Country", &["country", "country music", "rural", "sul", "americana", "violao", "nashville"]),
                    ("Pop", &["pop", "pop music", "danca", "hit", "radio", "famoso", "perform"]),
                    ("Soul/R&B", &["soul", "r&b", "rhythm", "blues", "cantora", "voz", "emocao"]),
                    ("Música eletrônica", &["eletronica", "edm", "dj", "club", "festa", "ritmo", "sintetizador"]),
                    ("Gospel", &["gospel", "igreja", "religioso", "fe", "canto", "coral", "espiritual"]),
                    ("Hip-hop", &["hip hop", "rap", "mc", "street", "urbano", "flow", "letra"]),
                ]
            }
        }
        "romance" => {
            if series {
                &[
                    ("Telenovela", &["telenovela", "novela", "casal", "amor", "drama", "relacao"]),
                    ("Romance adulto", &["adulto", "maduro", "complexo", "profundo", "relacao", "intenso", "sophisticado"]),
                    ("Triângulo amoroso", &["triangulo", "dois", "rival", "escolha", "jealous", "comparar", "amor"]),
                    ("Proibido", &["proibido", "tabu", "diferenca", "classe", "sociedade", "aceitar", "amor"]),
                    ("Reencontro", &["reencontro", "volta", "passado", "antigo amor", "saudade", "retorno", "reconciliacao"]),
                    ("Melodrama", &["melodrama", "drama", "emocao", "intenso", "coracao", "passao", "tragedia"]),
                    ("Telenovela", &["telenovela", "novela", "casal", "amor", "drama", "relacao", "brasileira"]),
                    ("Antologia romântica", &["antologia", "anthology", "amor", "casal", "romance", "historias"]),
                    ("Adulto", &["adulto", "maduro", "complexo", "profundo", "relacao", "intenso", "sophisticado", "explícito"]),
                ]
            } else {
                &[
                    ("Paixão", &["paixao", "amor", "amantes", "obsessao", "desejo", "seducao", "intenso", "apaixonado"]),
                    ("Primeiro amor", &["primeiro amor", "first love", "adolescente", "escola", "juventude", "inocente", "jovem"]),
                    ("Arranjado", &["casamento", "wedding", "noivo", "fingir", "contrato", "casamenteiro", "arranjad", "arranjo"]),
                    ("Triângulo", &["triangulo", "dois", "amigo", "rival", "escolha", "comparar", "jealous", "amor"]),
                    ("Destino", &["destino", "fate", "encontro", "casual", "coincidencia", "acaso", "sorte"]),
                    ("Segunda chance", &["segunda chance", "recomecar", "divorcio", "separacao", "reconciliacao", "redencao"]),
                    ("Proibido", &["proibido", "tabu", "diferenca", "classe", "idade", "familia", "aceitar", "sociedade"]),
                    ("Comédia romântica", &["comedia romantica", "romcom", "lighthearted", "feel good", "engracado", "divertido", "leve"]),
                    ("Romance adolescente", &["adolescente", "young", "escola", "first love", "juventude", "inocente", "descoberta"]),
                    ("Casamento", &["casamento", "wedding", "noivo", "casal", "familia", "celebracao", "cerimonia"]),
                    ("Melodrama", &["melodrama", "tragedia", "drama", "emocao", "intenso", "coracao", "passao"]),
                    ("Arrependimento", &["arrependimento", "regret", "erro", "perdao", "segunda chance", "redencao", "volta"]),
                    ("Reencontro", &["reencontro", "volta", "reencontrar", "passado", "antigo amor", "saudade", "retorno"]),
                    ("Amizade que vira amor", &["amizade", "amigo", "virar amor", "sentimento", "descoberta", "complicado", "latente"]),
                    ("Separação", &["separacao", "divorcio", "fim", "longe", "distancia", "saudade", "ausencia"]),
                ]
            }
        }
        "suspense" => {
            if series {
                &[
                    ("Investigação", &["investigacao", "investigar", "caso", "procurar", "verdade", "evidencia", "segredo"]),
                    ("Serial killer", &["serial killer", "assassino", "homicidio", "perfil", "vitima", "pessoa", "protagonista"]),
                    ("Espionagem", &["espi", "spy", "agente", "infiltracao", "segredo", "missao", "identidade"]),
                    ("Conspiração", &["conspiracao", "segredo", "governo", "oculto", "verdade", "mentira", "esquema"]),
                    ("Desaparecido", &["desaparecido", "missing", "sumiu", "procurad", "encontr", "sequestro", "resgatar"]),
                    ("Manipulação", &["manipulacao", "controle", "jogo", "psicologico", "mentira", "enganar", "gato"]),
                    ("Legal/jurídico", &["advogado", "tribunal", "juiz", "lei", "caso", "julgamento", "direito", "advogado"]),
                    ("Político", &["politica", "governo", "eleicao", "senador", "presidente", "campanha", "poder", "capitolio"]),
                    ("Tech/cyber", &["tecnologia", "computador", "digital", "hacker", "internet", "sistema", "dados", "ciber"]),
                ]
            } else {
                &[
                    ("Perseguição", &["persegui", "chase", "fuga", "escape", "hunt", "correr", "perseguido", "cat-and-mouse"]),
                    ("Sequestro", &["sequestro", "kidnap", "refem", "cativeiro", "resgate", "preso", "reféns", "abducao"]),
                    ("Traição", &["traicao", "betrayal", "segredo", "suspeita", "mentira", "inocente", "culpado", "desonesto"]),
                    ("Assassinato", &["assassinato", "homicidio", "matar", "morto", "veneno", "arma", "crime", "vitima"]),
                    ("Espionagem", &["espi", "spy", "agente", "segredo", "identidade", "missao", "infiltra", "espiar"]),
                    ("Refém", &["refem", "captive", "preso", "reféns", "liberdade", "resgate", "sequestro"]),
                    ("Paranoia", &["paranoia", "suspeita", "confiar", "mentira", "segredo", "observar", "vigilancia"]),
                    ("Fuga", &["fuga", "escape", "perseguicao", "evadir", "liberdade", "perseguido", "correr"]),
                    ("Vigilância", &["vigilancia", "observar", "seguir", "monitorar", "espiar", "rastrear", "suspeita"]),
                    ("Crime passional", &["crime passional", "passional", "obsessao", "amor", "vinganca", "crime", "emocao"]),
                    ("Desaparecimento", &["desaparecimento", "missing", "sumiu", "procurad", "encontr", "sequestro", "resgatar"]),
                    ("Jogo psicológico", &["jogo", "psicologico", "manipulacao", "controle", "gato e rato", "psicopata", "mental"]),
                    ("Testemunha", &["testemunha", "depoimento", "olhou", "viu", "sabia", "presenciou", "segredo"]),
                    ("Plano", &["plano", "esquema", "conspiracao", "trama", "golpe", "manipulacao", "criado"]),
                    ("Conspiração familiar", &["familia", "conspiracao", "segredo", "parente", "oculto", "mentira", "verdade"]),
                ]
            }
        }
        "anime" => {
            // anime tem o mesmo vocabulário em filme e série — a demografia
            // e os tropos valem para ambos; séries ganham um extra de
            // "long-running" (temporadas).
            let base: &[(&'static str, &'static [&'static str])] = &[
                // demografias
                ("Shonen", &["shonen", "shounen", "acao", "aventura", "guerreiro", "luta", "poder", "heroismo", "protagonista masculino", "battle"]),
                ("Shojo", &["shojo", "shoujo", "romance", "amor", "adolescente", "escola", "paixao", "juvenil", "protagonista feminina", "first love"]),
                ("Seinen", &["seinen", "drama", "psicologico", "maduro", "realista", "violento", "escuro", "proibido", "mature", "dark"]),
                ("Josei", &["josei", "adulto", "maduro", "relacionamento", "trabalho", "vida adulta", "drama"]),
                ("Kodomo", &["kodomo", "kodomomuke", "kodomomukesque", "crianca", "kids", "infantil", "bebe", "children"]),
                // sub-gêneros
                ("Isekai", &["isekai", "outro mundo", "transportado", "reencarnado", "portal", "segundo mundo", "dungeon", "fantasy world"]),
                ("Mecha", &["mecha", "robo", "robot", "piloto", "nave", "guerra", "maquina gigante", "giant robot", "mobile suit"]),
                ("Slice of life", &["slice of life", "slice-of-life", "cotidiano", "escola", "amigos", "vida diaria", "simples", "school life", "comedy"]),
                ("Iyashikei", &["iyashikei", "iyashi", "healing", "curativo", "relaxante", "calmo", "tranquilo", "cozy", "descanso"]),
                ("Harem", &["harem", "harém", "haren", "multiplas", "escolher", "donzela", "heroinas", "romance"]),
                ("Harem reverso", &["reverse harem", "otome", "harém reverso", "multiplos pretendentes", "garotos", "escolher", "josei"]),
                ("Espiritual/Demônios", &["espiritual", "demons", "demônio", "fantasma", "santuario", "espirito", "soul", "maligno", "supernatural"]),
                ("Artes marciais", &["artes marciais", "martial arts", "karate", "kung fu", "luta", "combate", "dojo", "treino"]),
                ("Ninja/Samurai", &["ninja", "samurai", "espada", "katana", "japao medieval", "feudal", "warrior"]),
                ("Esporte", &["esporte", "futebol", "basquete", "corrida", "competicao", "atleta", "treino", "sports"]),
                ("Terror", &["terror", "horror", "medo", "sinistro", "assustador", "pesadelo", "scary", "gore", "monstro"]),
                ("Fantasia", &["fantasia", "magia", "mago", "feitico", "reino", "dragao", "encantado", "fantasy", "magic"]),
                ("Espaço/Ficção", &["espaco", "space", "alien", "nave", "planeta", "futuro", "sci-fi", "scifi", "cyberpunk"]),
                ("Viagem no tempo", &["viagem no tempo", "time travel", "passado", "futuro", "temporal", "regress", "retorno"]),
                ("Vampiro", &["vampiro", "vampire", "dracula", "noite", "sangue", "eterno"]),
                ("Comédia", &["comedia", "engracado", "humor", "divertido", "parodia", "piada", "leve"]),
                ("Romance", &["romance", "amor", "paixao", "casal", "relacao", "sentimento", "coracao"]),
                ("Drama", &["drama", "emocao", "triste", "pesado", "vida", "serio", "profundo"]),
                ("Mistério", &["misterio", "enigma", "segredo", "investigacao", "caso", "desaparecido", "procurar"]),
                ("Escolar", &["escola", "school", "estudante", "aula", "universidade", "colega", "faculdade"]),
                ("Idol/Música", &["idol", "cantor", "cantora", "musica", "banda", "performance", "concerto", "star"]),
                ("Culinária", &["comida", "culinaria", "chef", "receita", "restaurante", "cozinha", "gastronomia"]),
                ("Sobrenatural", &["sobrenatural", "espirito", "fantasma", "yokai", "mito", "lenda", "espiritual"]),
                ("Psicológico", &["psicologico", "mente", "trauma", "paranoia", "delirio", "insano", "disturbio"]),
                ("Cyberpunk", &["cyberpunk", "neon", "futuro", "tecnologia", "hack", "distopia", "cyber"]),
                ("Pós-apocalíptico", &["pos-apocaliptico", "destruicao", "fim do mundo", "supervivencia", "ruinas", "virus"]),
                ("Policial", &["policial", "detetive", "investigacao", "crime", "delegado", "fbi", "caso"]),
                ("Aventura", &["aventura", "explorar", "jornada", "viagem", "descoberta", "mundo", "exploracao"]),
                ("Kids/Família", &["crianca", "familia", "infantil", "kids", "diversao", "brinquedo", "leve"]),
                ("Ecchi", &["ecchi", "sugestivo", "risqué", "fanservice", "sensual", "levemente adulto", "apimentado"]),
                ("Garota mágica", &["magical girl", "mahou shoujo", "magica", "transformacao", "varinha", "encantamento", "salvar", "shoujo"]),
                ("Histórico/Jidai", &["jidai geki", "historico", "periodo", "japao antigo", "feudal", "era", "samurai", "period drama"]),
                ("Militar", &["militar", "guerra", "exercito", "soldado", "batalha", "combate", "arma", "military", "regimento"]),
                ("Sobrevivência", &["sobrevivencia", "survival", "stranded", "isolado", "naufrago", "preso", "fuga", "perigo"]),
                ("Dungeon", &["dungeon", "masmorra", "labirinto", "andares", "monstro", "labyrinth", "calabouço", "andares"]),
                ("Cultivo/Xianxia", &["xianxia", "cultivo", "cultivation", "nivel", "reino", "espiritual", "energia", "power level", "martial"]),
                ("Vilã/Regressora", &["villainess", "vilã", "otome game", "regressor", "regress", "volta no tempo", "segunda chance", "reencarnada"]),
                ("Lobisomem", &["lobisomem", "werewolf", "lobo", "transformacao", "lua cheia", "metamorfose", "fera"]),
                ("Zumbi", &["zumbi", "zombie", "infectado", "apocalipse", "virus", "outbreak", "pos-apocaliptico"]),
                ("Super-herói", &["super heroi", "superhero", "poderes", "quirk", "individualidade", "salvar", "vigilante"]),
                ("Filme", &["filme", "movie", "cinema", "estudio", "longa", "anime film", "theatrical"]),
                // themes oficiais do MyAnimeList que ainda faltavam
                ("Boys Love", &["boys love", "bl", "yaoi", "shounen ai", "homossexual", "gay", "masculino"]),
                ("Girls Love", &["girls love", "gl", "yuri", "shoujo ai", "lésbica", "feminino"]),
                ("Gourmet", &["gourmet", "culinaria", "comida", "chef", "receita", "gastronomia", "cozinha", "culinario"]),
                ("Paródia", &["parodia", "parody", "satira", "zoacao", "cliche", "engracado", "mock"]),
                ("Reencarnação", &["reencarnacao", "reincarnation", "reencarnado", "volta", "nascer de novo", "transmigracao"]),
                ("Corrida", &["corrida", "race", "racing", "carro", "automovel", "velocidade", "piloto"]),
                ("Video game", &["video game", "game", "jogo", "rpg", "level", "missao", "dungeon", "gameplay"]),
                ("Médico", &["medico", "medical", "hospital", "enfermagem", "cirurgia", "paciente", "doenca", "tratamento"]),
                ("Workplace", &["workplace", "trabalho", "escritorio", "empresa", "carreira", "profissao", "chefe", "emprego"]),
                ("Crime organizado", &["crime organizado", "mafia", "yakuza", "gangue", "trafico", "yakuza", "underworld"]),
                ("Estratégia", &["estrategia", "strategy", "tatico", "guerra", "plano", "comando", "xadrez"]),
                ("Super poderes", &["super power", "poderes", "supernatural", "habilidade", "energia", "forca", "magia"]),
                ("Esportes em equipe", &["team sports", "esporte", "time", "futebol", "basquete", "coletivo", "equipa"]),
                ("Idolos", &["idol", "idols", "cantor", "cantora", "banda", "performance", "concerto", "star", "musica"]),
                ("Humor visual", &["gag humor", "slapstick", "visual", "piada", "engracado", "comedia", "visual gag"]),
                ("Gore", &["gore", "graphic", "violento", "sangue", "mutilacao", "brutal", "explicit"]),
                ("Triângulo amoroso", &["love polygon", "triangulo", "dois", "rival", "escolha", "jealous", "comparar"]),
                ("Avant-garde", &["avant garde", "experimental", "abstrato", "artistico", "surreal", "experimental"]),
                // restante dos themes oficiais do MyAnimeList
                ("Antropomórfico", &["anthropomorphic", "kemonomimi", "orecudos", "cauda", "animal", "fero", "kemono"]),
                ("Crossdressing", &["crossdressing", "travestido", "disfarce", "se passando", "identidade", "roupa", "ocultar"]),
                ("Delinquentes", &["delinquente", "delinquent", "bad boy", "rebelde", "gangue", "marginal", "problema"]),
                ("Educativo", &["educational", "educativo", "aprendizado", "ensino", "conhecimento", "escola", "lição"]),
                ("Jogo de alto risco", &["high stakes", "aposta", "jogo", "desafio", "risco", "competicao", "premio", "perder"]),
                ("Mitologia", &["mythology", "mito", "mitologia", "deus", "divindade", "gods", "olympus", "folclore"]),
                ("Cultura otaku", &["otaku", "otaku culture", "cosplay", "convencao", "anime", "manga", "fandom", "hobby"]),
                ("Artes cênicas", &["performing arts", "danca", "teatro", "ballet", "opera", "palco", "coreografia", "artes"]),
                ("Pets", &["pet", "pets", "animal", "cachorro", "gato", "bichinho", "estimacao", "fofo"]),
                ("Showbiz", &["showbiz", "entretenimento", "celebridade", "ator", "atriz", "famoso", "industria", "midia"]),
                ("Fantasia urbana", &["urban fantasy", "urbano", "cidade", "moderno", "magia", "urbana", "mundo real"]),
                ("Artes visuais", &["visual arts", "arte", "pintura", "desenho", "escultura", "fotografia", "artista", "criacao"]),
                ("Status quo romântico", &["love status quo", "romance", "casal", "fofo", "fofura", "flirty", "namoro", "diario"]),
                ("Troca de corpo", &["body swap", "troca de corpo", "corpos", "transformacao", "mudar de corpo", "identidade"]),
                ("Erótico", &["erotica", "erotico", "hentai", "adulto", "sexual", "explícito", "18+"]),
            ];
            if series {
                // séries de anime são poucas no catálogo (~40) — a lista
                // de 60+ sub-gêneros ficaria granular demais e nenhuma
                // fileira atingiria o mínimo. Esta lista segue a
                // taxonomia oficial de gêneros do MyAnimeList,
                // agrupando temas correlatos para caber no catálogo.
                &[
                    // demografias MAL (keywords próprias — os gêneros
                    // do site raramente trazem shounen/isekai etc.)
                    ("Shonen", &["shonen", "shounen"]),
                    ("Shoujo", &["shojo", "shoujo"]),
                    ("Seinen", &["seinen"]),
                    ("Josei", &["josei"]),
                    ("Kodomo", &["kodomo", "kids"]),
                    // gêneros MAL
                    ("Ação", &["acao", "battle", "batalha", "luta", "combate", "guerreiro", "acao-aventura"]),
                    ("Aventura", &["aventura", "explorar", "jornada", "viagem", "descoberta", "mundo", "exploracao"]),
                    ("Comédia", &["comedia", "engracado", "humor", "divertido", "parodia", "leve", "gag", "slapstick"]),
                    ("Drama", &["drama", "emocao", "triste", "pesado", "serio", "profundo", "familia", "superacao", "trauma", "vida", "entretenimento"]),
                    ("Fantasia", &["fantasia", "magia", "mago", "feitico", "reino", "dragao", "encantado", "fantasy", "magic", "mito", "deus", "mitologia", "hunter", "guild"]),
                    ("Ficção/Sci-fi", &["ficcao", "sci-fi", "scifi", "espaco", "space", "alien", "nave", "planeta", "futuro", "cyberpunk", "tecnologia", "inteligencia artificial", "virtual"]),
                    ("Terror", &["terror", "horror", "medo", "sinistro", "assustador", "pesadelo", "scary", "monstro", "sangue", "violento", "gore", "zumbi"]),
                    ("Mistério", &["misterio", "enigma", "segredo", "investigacao", "caso", "desaparecido", "procurar", "detetive"]),
                    ("Psicológico", &["psicologico", "mente", "trauma", "paranoia", "delirio", "insano", "disturbio", "complexo"]),
                    ("Mecha", &["mecha", "robo", "robot", "piloto", "maquina gigante", "giant robot", "mobile suit"]),
                    ("Militar/Guerra", &["militar", "guerra", "exercito", "soldado", "batalha", "regimento", "armada"]),
                    ("Histórico", &["historico", "periodo", "japao antigo", "feudal", "era", "samurai", "antiguidade", "medieval", "seculo"]),
                    ("Slice of life", &["slice of life", "slice-of-life", "cotidiano", "vida diaria", "simples", "school life", "iyashikei", "healing", "curativo", "relaxante", "cozy"]),
                    ("Escolar", &["escola", "estudante", "aula", "universidade", "colega", "faculdade", "colegio", "adolescente", "school"]),
                    ("Romance", &["romance", "amor", "paixao", "casal", "relacao", "sentimento", "coracao", "harem", "otome", "triangulo", "namoro", "magical girl", "first love"]),
                    ("Sobrenatural", &["sobrenatural", "espirito", "fantasma", "yokai", "mito", "lenda", "espiritual", "demonio", "maligno", "soul", "alma", "mitologia"]),
                    ("Esporte", &["esporte", "futebol", "basquete", "corrida", "competicao", "atleta", "treino", "sports", "racing", "luta"]),
                    ("Game/Duel", &["duel", "game", "cartas", "gameplay", "rpg", "game de cartas"]),
                    ("Super Poderes", &["poderes", "super power", "supernatural", "habilidade", "energia", "forca", "quirk", "individualidade"]),
                    ("Ecchi", &["ecchi", "sugestivo", "risqué", "fanservice", "sensual", "apimentado", "erotico", "hentai"]),
                    ("Isekai", &["isekai", "outro mundo", "transportado", "reencarnado", "portal", "segundo mundo", "dungeon", "fantasy world"]),
                    ("Sobrevivência", &["sobrevivencia", "survival", "stranded", "isolado", "naufrago", "preso", "fuga", "perigo", "escuro"]),
                    ("Antologia", &["antologia", "anthology", "episodio", "cada historia", "standalone"]),
                ]
            } else {
                base
            }
        }
        _ => &[],
    }
}

/// Regras de sub-gênero efetivas. Para séries, combina os sub-gêneros
/// específicos de TV (sitcom, procedural, telenovela...) com TODOS os
/// sub-gêneros de filme — a sinopse classifica igual nos dois tipos.
/// Anime já tem lista unificada, então não duplica.
fn merge_sub_rules(
    out: &mut Vec<(&'static str, Vec<String>)>,
    raw: &'static [(&'static str, &'static [&'static str])],
) {
    for (label, kws) in raw {
        let nlabel = norm(label);
        let kws_norm: Vec<String> = kws
            .iter()
            .map(|k| {
                genre::fold(&k.replace('-', " ").replace('_', " "))
            })
            .filter(|k| !k.is_empty())
            .collect();
        if let Some((_, existing)) = out.iter_mut().find(|(l, _)| norm(l) == nlabel) {
            for k in kws_norm {
                if !existing.contains(&k) {
                    existing.push(k);
                }
            }
        } else {
            out.push((label, kws_norm));
        }
    }
}

/// Regras de sub-gênero efetivas. Para séries, combina os sub-gêneros
/// específicos de TV (sitcom, procedural, telenovela...) com TODOS os
/// sub-gêneros de filme — a sinopse classifica igual nos dois tipos.
/// Regras com o mesmo rótulo são fundidas numa só (sem fileiras
/// duplicadas) e as keywords são normalizadas sem acento/hífen para
/// casar com os haystacks (também normalizados).
fn sub_genre_rules(main: &str, series: bool) -> Vec<(&'static str, Vec<String>)> {
    let mut out: Vec<(&'static str, Vec<String>)> = Vec::new();
    if series && main != "anime" {
        merge_sub_rules(&mut out, sub_genre_rules_raw(main, true));
        merge_sub_rules(&mut out, sub_genre_rules_raw(main, false));
    } else {
        merge_sub_rules(&mut out, sub_genre_rules_raw(main, series));
    }
    out
}

/// Scoring das fileiras de sub-gênero da página de gênero — roda em
/// thread porque o pool completo de candidatos × centenas de keywords
/// congelava a UI. `items` retornados são POSIÇÕES no slice `movies`
/// (o caller mapeia de volta pros índices do catálogo).
fn compute_genre_rows(
    main: &str,
    want_series: bool,
    movies: &[Movie],
) -> Vec<HomeRow> {
    let mut rows: Vec<HomeRow> = Vec::new();
    // info TMDB só do cache (nunca bloqueia — a thread de warm preenche)
    let infos: Vec<Option<crate::tmdb::TmdbInfo>> =
        movies.iter().map(crate::tmdb::cached).collect();

    // ---- keywords TMDB mais frequentes viram as fileiras ----
    // (cada filme aparece em TODA fileira cujo keyword ele possui)
    let mut freq: HashMap<String, usize> = HashMap::new();
    let mut kw_movies: HashMap<String, Vec<usize>> = HashMap::new();
    for (pos, _m) in movies.iter().enumerate() {
        let Some(ti) = &infos[pos] else { continue };
        let mut seen = HashSet::new();
        for k in &ti.keywords {
            let kk = genre::fold(&k.replace('-', " ").replace('_', " "));
            if kk.is_empty()
                || META_KW.contains(&kk.as_str())
                || kk.starts_with("based on ")
                || kk.contains("creditsstinger")
                || kk == main
                || genre::canonical_genres(&kk).iter().any(|c| c == main)
                || !seen.insert(kk.clone())
            {
                continue;
            }
            *freq.entry(kk.clone()).or_default() += 1;
            kw_movies.entry(kk).or_default().push(pos);
        }
    }
    let mut top: Vec<(String, usize)> = freq.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    // anime tem poucos títulos no catálogo — mínimo menor pra
    // fileiras não ficarem vazias
    let kw_min = if main == "anime" { 4 } else { 6 };
    for (kw, cnt) in top.into_iter().take(9) {
        if cnt < kw_min {
            break;
        }
        if let Some(items) = kw_movies.get(&kw) {
            rows.push(HomeRow {
                label: kw_label(&kw),
                key: String::new(),
                items: items.iter().take(60).copied().collect(),
                hero: false,
            });
        }
    }

    // ---- regras de sub-gênero SEMPRE rodam e fazem merge com
    // as fileiras de keyword — dedup por sobreposição >50% dos itens
    // (evita "Slasher" de regra + "Serial Killer" de keyword repetidos)
    let rules = sub_genre_rules(main, want_series);
    if !rules.is_empty() {
        let mut subs: Vec<Vec<usize>> = vec![Vec::new(); rules.len()];
        for (pos, m) in movies.iter().enumerate() {
            let mut tmdb_hay = infos[pos]
                .as_ref()
                .map(crate::tmdb::haystack)
                .unwrap_or_default();
            // anime: labels oficiais do MyAnimeList (via Jikan) valem
            // como sinal forte — só busca no cache, warm roda em bg
            if main == "anime" {
                if let Some(mi) = crate::mal::cached(m) {
                    tmdb_hay.push_str(&crate::mal::haystack(&mi));
                }
            }
            tmdb_hay.push(' ');
            let mut tag_hay = String::from(" ");
            for g in &m.genres {
                for key in genre::canonical_genres(g) {
                    if key != main {
                        tag_hay.push_str(&key);
                        tag_hay.push(' ');
                    }
                }
                for w in genre::clean_genre(g).split_whitespace() {
                    if w == main {
                        continue;
                    }
                    if let Some(ck) = genre::single_alias(w) {
                        if ck == main {
                            continue;
                        }
                    }
                    tag_hay.push_str(w);
                    tag_hay.push(' ');
                }
            }
            let mut text_hay = format!(" {} ", norm(&m.title));
            if let Some(s) = &m.synopsis {
                text_hay.push_str(&norm(s));
                text_hay.push(' ');
            }
            // anime: o título injeta demografia/tropo — os gêneros
            // do post são genéricos demais pra classificar
            if main == "anime" {
                if let Some(h) = anime_hint(&m.title) {
                    text_hay.push_str(h);
                    text_hay.push(' ');
                }
            }
            // score por sub-gênero; o filme entra em TODOS que
            // atingirem ~50% do melhor score (multi-pertencimento,
            // no máx. 3 fileiras) em vez de só o vencedor
            let mut scores: Vec<(usize, usize)> = Vec::with_capacity(rules.len());
            let mut best = 0usize;
            for (bi, (_, kws)) in rules.iter().enumerate() {
                let mut score = 0usize;
                for k in kws {
                    if kw_hit(&tmdb_hay, k.as_str()) {
                        score += 4;
                    }
                    if kw_hit(&tag_hay, k.as_str()) {
                        score += 3;
                    }
                    if kw_hit(&text_hay, k.as_str()) {
                        score += 1;
                    }
                }
                if score > 0 {
                    scores.push((score, bi));
                    if score > best {
                        best = score;
                    }
                }
            }
            if best > 0 {
                // 35% do melhor score: com a lista fundida de regras
                // de série+filme, sub-gêneros de nicho não atingiam
                // 50% e morriam sem fileira
                let thresh = (best as f32 * 0.35).ceil() as usize;
                scores.sort_by(|a, b| b.0.cmp(&a.0));
                for (score, bi) in scores.into_iter().take(3) {
                    if score >= thresh {
                        subs[bi].push(pos);
                    }
                }
            }
        }
        // candidatos de regra → dedup contra fileiras existentes
        for (bi, (label, _)) in rules.iter().enumerate() {
            if rows.len() >= 18 {
                break;
            }
            // séries têm pool menor que filmes (e anime o menor de
            // todos) — mínimo menor pra fileiras não ficarem vazias
            let min_items = if main == "anime" || want_series { 4 } else { 6 };
            if subs[bi].len() < min_items {
                continue;
            }
            let items: Vec<usize> = subs[bi].iter().take(60).copied().collect();
            // pula só se ~75% dos itens já estão cobertos por outra
            // fileira — com multi-pertencimento, 50% matava fileiras
            // legítimas de série (pools pequenos sobrepõem muito)
            let dup = rows.iter().any(|r| {
                let inter = items
                    .iter()
                    .filter(|i| r.items.contains(i))
                    .count();
                inter * 4 > items.len().min(r.items.len()) * 3
            });
            if !dup {
                rows.push(HomeRow {
                    label: (*label).to_string(),
                    key: String::new(),
                    items,
                    hero: false,
                });
            }
        }
    }

    // fallback: gênero com poucos itens não forma nenhuma fileira de
    // sub-gênero — mostra tudo numa fileira só pra "Ver todos" nunca
    // ficar vazio (biografia, faroeste, classico, guerra...)
    if rows.is_empty() {
        let items: Vec<usize> = (0..movies.len()).take(60).collect();
        if !items.is_empty() {
            rows.push(HomeRow {
                label: if want_series {
                    "Séries".to_string()
                } else {
                    "Filmes".to_string()
                },
                key: String::new(),
                items,
                hero: false,
            });
        }
    }
    rows
}


/// Match de keyword contra haystack normalizado (com espaços nas bordas).
/// Keywords com >=5 chars usam substring (cobre stems tipo "persegu",
/// "investig"); 4 ou menos exigem palavra inteira — senão "caso" casaria
/// dentro de "casamento", "gol" dentro de "golpe", "mar" em "maravilhoso".
fn kw_hit(hay: &str, k: &str) -> bool {
    if k.len() >= 5 {
        hay.contains(k)
    } else {
        hay.contains(&format!(" {k} "))
    }
}

/// Keywords TMDB genéricas/meta — não são sub-gêneros de verdade.
const META_KW: &[&str] = &[
    "baseado em livro", "baseado em filme", "baseado em historia real",
    "sequela", "prequela", "remake", "reboot", "spin off", "adaptacao",
    "duringcreditsstinger", "after credits", "3d", "widescreen",
    "director s cut", "versao restaurada", "marvel cinematic universe",
    "dc comics", "quadrinhos", "comic book adaptation", "hq",
    "segundo filme", "terceiro filme", "quarto filme",
    // meta-keywords de anime — não viram fileira própria
    "anime", "manga", "manga adaptation", "anime series", "anime film",
    "tv anime", "japanese animation", "animation", "manhwa", "manhua",
    "webtoon", "animated", "japanese", "japan",
    // meta/formatos/credits em inglês (TMDB devolve keywords em EN)
    "sequel", "prequel", "remake", "reboot", "spin off", "adaptation",
    "short film", "live action and animation", "3d animation",
    "2d animation", "adult animation", "woman director", "female director",
    "independent film", "indie film", "making of", "behind the scenes",
    "interview", "teaser", "trailer", "based on comic", "based on manga",
    "based on cartoon", "based on light novel", "based on video game",
    "based on true story", "based on novel or book", "based on tv series",
    "based on children s book", "based on play or musical",
    "based on short story", "based on toy", "based on theme park ride",
    // keywords emocionais/genéricas que viravam "subgênero"
    "admiring", "amusing", "amused", "adoring", "affectation", "vibrant",
    "lighthearted", "playful", "joyful", "hilarious", "heartwarming",
    "touching", "emotional", "exciting", "suspenseful", "dramatic",
    "funny", "romantic", "beautiful", "stunning", "breathtaking",
    // nomes diretos de gêneros principais em EN
    "action", "adventure", "comedy", "crime", "documentary", "drama",
    "family", "fantasy", "history", "horror", "music", "mystery",
    "romance", "science fiction", "thriller", "war", "western", "sport",
    "biography", "classic",
];

/// Tradução PT-BR dos keywords TMDB mais comuns (keywords vêm em inglês
/// mesmo com language=pt-BR — são gerados por usuários).
const KW_PT: &[(&str, &str)] = &[
    ("serial killer", "Assassino em série"),
    ("psychological thriller", "Suspense psicológico"),
    ("revenge", "Vingança"),
    ("survival", "Sobrevivência"),
    ("zombie", "Zumbi"),
    ("slasher", "Slasher"),
    ("haunted house", "Casa assombrada"),
    ("supernatural", "Sobrenatural"),
    ("possession", "Possessão"),
    ("exorcism", "Exorcismo"),
    ("torture", "Tortura"),
    ("gore", "Gore"),
    ("vampire", "Vampiro"),
    ("werewolf", "Lobisomem"),
    ("monster", "Monstro"),
    ("creature", "Criatura"),
    ("ghost", "Fantasma"),
    ("demon", "Demônio"),
    ("witch", "Bruxa"),
    ("magic", "Magia"),
    ("coming of age", "Maioridade"),
    ("first love", "Primeiro amor"),
    ("love triangle", "Triângulo amoroso"),
    ("arranged marriage", "Casamento arranjado"),
    ("childhood sweetheart", "Amor de infância"),
    ("forbidden love", "Amor proibido"),
    ("second chance", "Segunda chance"),
    ("mistaken identity", "Identidade trocada"),
    ("time loop", "Loop temporal"),
    ("time travel", "Viagem no tempo"),
    ("artificial intelligence", "Inteligência artificial"),
    ("space", "Viagem espacial"),
    ("alien", "Alienígena"),
    ("apocalypse", "Apocalipse"),
    ("dystopia", "Distopia"),
    ("utopia", "Utopia"),
    ("heist", "Assalto"),
    ("bank robbery", "Roubo a banco"),
    ("mafia", "Máfia"),
    ("cartel", "Cartel"),
    ("drug", "Droga"),
    ("murder", "Assassinato"),
    ("murder mystery", "Mistério de assassinato"),
    ("detective", "Detetive"),
    ("police", "Polícia"),
    ("undercover", "Agente disfarçado"),
    ("espionage", "Espionagem"),
    ("spy", "Espião"),
    ("hostage", "Refém"),
    ("kidnapping", "Sequestro"),
    ("chase", "Perseguição"),
    ("car chase", "Perseguição de carro"),
    ("gunfight", "Tiroteio"),
    ("explosion", "Explosão"),
    ("superhero", "Super-herói"),
    ("vigilante", "Justiceiro"),
    ("mercenary", "Mercenário"),
    ("soldier", "Soldado"),
    ("war", "Guerra"),
    ("world war ii", "2ª Guerra Mundial"),
    ("vietnam", "Vietnã"),
    ("prison", "Prisão"),
    ("prison break", "Fuga da prisão"),
    ("true story", "Baseado em fatos"),
    ("biopic", "Biografia"),
    ("music", "Música"),
    ("musician", "Músico"),
    ("band", "Banda"),
    ("concert", "Concerto"),
    ("broadway", "Broadway"),
    ("animation", "Animação"),
    ("animated", "Animação"),
    ("family", "Família"),
    ("children", "Crianças"),
    ("friendship", "Amizade"),
    ("school", "Escola"),
    ("college", "Faculdade"),
    ("university", "Universidade"),
    ("teacher", "Professor"),
    ("bullying", "Bullying"),
    ("adoption", "Adoção"),
    ("pet", "Animal de estimação"),
    ("dog", "Cachorro"),
    ("christmas", "Natal"),
    ("vacation", "Férias"),
    ("sports", "Esportes"),
    ("soccer", "Futebol"),
    ("football", "Futebol"),
    ("basketball", "Basquete"),
    ("boxing", "Boxe"),
    ("mma", "MMA"),
    ("racing", "Corrida"),
    ("olympics", "Olimpíadas"),
    ("cooking", "Culinária"),
    ("chef", "Chef"),
    ("food", "Comida"),
    ("nature", "Natureza"),
    ("wildlife", "Vida selvagem"),
    ("ocean", "Oceano"),
    ("shark", "Tubarão"),
    ("dinosaur", "Dinossauro"),
    ("pirate", "Pirata"),
    ("treasure", "Tesouro"),
    ("treasure hunt", "Caça ao tesouro"),
    ("adventure", "Aventura"),
    ("journey", "Jornada"),
    ("quest", "Missão"),
    ("fantasy", "Fantasia"),
    ("dragon", "Dragão"),
    ("wizard", "Mago"),
    ("fairy", "Fada"),
    ("princess", "Princesa"),
    ("kingdom", "Reino"),
    ("mythology", "Mitologia"),
    ("god", "Deus"),
    ("horror", "Terror"),
    ("scary", "Assustador"),
    ("creepy", "Arrepiante"),
    ("jump scare", "Sustos"),
    ("cult", "Cult"),
    ("found footage", "Câmera na mão"),
    ("mockumentary", "Mockumentário"),
    ("documentary", "Documentário"),
    ("biography", "Biografia"),
    ("drama", "Drama"),
    ("romance", "Romance"),
    ("comedy", "Comédia"),
    ("romantic comedy", "Comédia romântica"),
    ("horror comedy", "Comédia de terror"),
    ("action comedy", "Comédia de ação"),
    ("dark comedy", "Comédia sombria"),
    ("satire", "Sátira"),
    ("parody", "Paródia"),
    ("western", "Faroeste"),
    ("classic", "Clássico"),
    ("silent film", "Cinema mudo"),
    ("noir", "Noir"),
    ("thriller", "Suspense"),
    ("mystery", "Mistério"),
    ("crime", "Crime"),
    ("gangster", "Gângster"),
    ("courtroom", "Tribunal"),
    ("courtroom drama", "Drama judicial"),
    ("medical", "Médico"),
    ("hospital", "Hospital"),
    ("disease", "Doença"),
    ("cancer", "Câncer"),
    ("mental illness", "Doença mental"),
    ("addiction", "Dependência"),
    ("redemption", "Redenção"),
    ("betrayal", "Traição"),
    ("secrets", "Segredos"),
    ("conspiracy", "Conspiração"),
    ("government", "Governo"),
    ("corruption", "Corrupção"),
    ("politics", "Política"),
    ("genocide", "Genocídio"),
    ("holocaust", "Holocausto"),
    ("poverty", "Pobreza"),
    ("homelessness", "Moradores de rua"),
    ("immigration", "Imigração"),
    ("refugee", "Refugiado"),
    ("wilderness", "Selva"),
    ("lost", "Perdido"),
    ("missing", "Desaparecido"),
    ("disappearance", "Desaparecimento"),
    ("investigation", "Investigação"),
    ("evidence", "Evidência"),
    ("clue", "Pista"),
    ("twist", "Reviravolta"),
    ("plot twist", "Reviravolta"),
    ("unreliable narrator", "Narrador não confiável"),
    ("multiple endings", "Múltiplos finais"),
    ("ambiguous ending", "Final ambíguo"),
    ("open ending", "Final aberto"),
    ("happy ending", "Final feliz"),
    ("sad ending", "Final triste"),
    ("bittersweet", "Agridoce"),
    ("childhood", "Infância"),
    ("teenage", "Adolescência"),
    ("high school", "Ensino médio"),
    ("graduation", "Formatura"),
    ("wedding", "Casamento"),
    ("marriage", "Casamento"),
    ("divorce", "Divórcio"),
    ("infidelity", "Infidelidade"),
    ("forbidden", "Proibido"),
    ("taboo", "Tabu"),
    ("reunion", "Reencontro"),
    ("first date", "Primeiro encontro"),
    ("blind date", "Encontro às cegas"),
    ("online dating", "Namoro online"),
    ("soulmates", "Almas gêmeas"),
    ("destiny", "Destino"),
    ("fate", "Destino"),
    ("prophecy", "Profecia"),
    ("spell", "Feitiço"),
    ("curse", "Maldição"),
    ("paranormal", "Paranormal"),
    ("ufo", "OVNI"),
    ("abduction", "Abdução"),
    ("afterlife", "Vida após a morte"),
    ("reincarnation", "Reencarnação"),
    ("parallel universe", "Universo paralelo"),
    ("multiverse", "Multiverso"),
    ("dimension", "Dimensão"),
    ("portal", "Portal"),
    ("teleportation", "Teletransporte"),
    ("invisibility", "Invisibilidade"),
    ("superpower", "Superpoder"),
    ("mutant", "Mutante"),
    ("android", "Android"),
    ("robot", "Robô"),
    ("cyborg", "Ciborgue"),
    ("clone", "Clone"),
    ("genetic", "Genético"),
    ("experiment", "Experimento"),
    ("lab", "Laboratório"),
    ("virus", "Vírus"),
    ("outbreak", "Surto"),
    ("pandemic", "Pandemia"),
    ("quarantine", "Quarentena"),
    ("vaccine", "Vacina"),
    ("plague", "Praga"),
    ("kaiju", "Monstro gigante"),
    ("giant", "Gigante"),
    ("animal attack", "Ataque de animal"),
    ("stranded", "Náufrago"),
    ("island", "Ilha"),
    ("desert", "Deserto"),
    ("jungle", "Selva"),
    ("forest", "Floresta"),
    ("mountain", "Montanha"),
    ("cave", "Caverna"),
    ("underground", "Subterrâneo"),
    ("bunker", "Bunker"),
    ("shelter", "Abrigo"),
    ("post apocalyptic", "Pós-apocalíptico"),
    ("totalitarian", "Totalitário"),
    ("regime", "Regime"),
    ("rebellion", "Rebelião"),
    ("revolution", "Revolução"),
    ("resistance", "Resistência"),
    ("freedom", "Liberdade"),
    ("oppression", "Opressão"),
    ("propaganda", "Propaganda"),
    ("surveillance", "Vigilância"),
    ("privacy", "Privacidade"),
    ("technology", "Tecnologia"),
    ("internet", "Internet"),
    ("social media", "Redes sociais"),
    ("phone", "Telefone"),
    ("cyber", "Ciber"),
    ("hacking", "Invasão"),
    ("hacker", "Hacker"),
    ("future", "Futuro"),
    ("past", "Passado"),
    ("memory", "Memória"),
    ("flashback", "Flashback"),
    ("dream", "Sonho"),
    ("nightmare", "Pesadelo"),
    ("hallucination", "Alucinação"),
    ("reality", "Realidade"),
    ("virtual reality", "Realidade virtual"),
    ("simulation", "Simulação"),
];

/// Rótulo de exibição pra um keyword normalizado: traduz EN→PT quando
/// conhecido, senão capitaliza cada palavra.
fn kw_label(kw: &str) -> String {
    if let Some((_, pt)) = KW_PT.iter().find(|(k, _)| *k == kw) {
        return (*pt).to_string();
    }
    kw.split(' ')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// (fundo, destaque) do pill de gênero — paleta cinematográfica por tema.
fn genre_style(key: &str) -> (egui::Color32, egui::Color32) {
    use egui::Color32 as C;
    let rgb = |r: u8, g: u8, b: u8| C::from_rgb(r, g, b);
    let (bg, fg) = match key {
        "acao" | "aventura" | "faroeste" => (rgb(56, 18, 14), rgb(255, 110, 90)),
        "terror" | "suspense" | "misterio" => (rgb(22, 14, 34), rgb(175, 125, 255)),
        "comedia" | "musical" => (rgb(52, 42, 10), rgb(255, 205, 70)),
        "romance" => (rgb(50, 14, 32), rgb(255, 125, 180)),
        "ficcao cientifica" | "ficcao" | "fantasia" => {
            (rgb(10, 34, 46), rgb(90, 215, 230))
        }
        "animacao" => (rgb(28, 46, 12), rgb(170, 230, 90)),
        "anime" => (rgb(64, 12, 34), rgb(255, 105, 180)),
        "documentario" | "biografia" | "classico" | "historia" => {
            (rgb(44, 36, 20), rgb(225, 195, 125))
        }
        "drama" | "guerra" => (rgb(46, 14, 18), rgb(255, 95, 105)),
        "esporte" => (rgb(12, 38, 30), rgb(95, 230, 160)),
        "familia" => (rgb(22, 36, 48), rgb(140, 200, 255)),
        _ => (rgb(30, 32, 42), rgb(205, 210, 220)),
    };
    (bg, fg)
}

fn rgb_to_hsv(c: egui::Color32) -> (f32, f32, f32) {
    let r = c.r() as f32 / 255.0;
    let g = c.g() as f32 / 255.0;
    let b = c.b() as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let h = if h < 0.0 { h + 360.0 } else { h };
    let s = if max == 0.0 { 0.0 } else { d / max };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> egui::Color32 {
    let h = h.rem_euclid(360.0) / 60.0;
    let i = h.floor() as i32;
    let f = h - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    let (r, g, b) = match i.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    egui::Color32::from_rgb(
        (r * 255.0) as u8,
        (g * 255.0) as u8,
        (b * 255.0) as u8,
    )
}

/// cor análoga: mesmo matiz deslocado `deg` graus na roda de cores
fn analogous(c: egui::Color32, deg: f32) -> egui::Color32 {
    let (h, s, v) = rgb_to_hsv(c);
    hsv_to_rgb(h + deg, s, v)
}

/// Ícone vetorial do gênero dentro do pill (grade 0..1 do rect).
fn paint_genre_icon(
    p: &egui::Painter,
    key: &str,
    rect: egui::Rect,
    c: egui::Color32,
) {
    let pt = |x: f32, y: f32| {
        rect.min + egui::vec2(x * rect.width(), y * rect.height())
    };
    let u = rect.width().min(rect.height());
    let poly = |pts: &[(f32, f32)]| {
        p.add(egui::Shape::convex_polygon(
            pts.iter().map(|&(x, y)| pt(x, y)).collect(),
            c,
            egui::Stroke::NONE,
        ));
    };
    let dot = |x: f32, y: f32, r: f32| p.circle_filled(pt(x, y), r * u, c);
    let line = |a: (f32, f32), b: (f32, f32), w: f32| {
        p.line_segment(
            [pt(a.0, a.1), pt(b.0, b.1)],
            egui::Stroke::new(w * u, c),
        );
    };
    match key {
        "romance" => {
            // coração
            p.circle_filled(pt(0.36, 0.36), 0.17 * u, c);
            p.circle_filled(pt(0.64, 0.36), 0.17 * u, c);
            poly(&[(0.5, 0.93), (0.13, 0.5), (0.87, 0.5)]);
        }
        "terror" => {
            // caveira
            p.circle_filled(pt(0.5, 0.4), 0.28 * u, c);
            let dk = egui::Color32::from_black_alpha(230);
            p.circle_filled(pt(0.38, 0.38), 0.065 * u, dk);
            p.circle_filled(pt(0.62, 0.38), 0.065 * u, dk);
            p.rect_filled(
                egui::Rect::from_min_max(pt(0.32, 0.58), pt(0.68, 0.86)),
                egui::CornerRadius::same(2),
                c,
            );
        }
        "acao" | "aventura" | "faroeste" => {
            // raio
            poly(&[
                (0.62, 0.05),
                (0.27, 0.55),
                (0.47, 0.55),
                (0.4, 0.95),
                (0.75, 0.42),
                (0.53, 0.42),
            ]);
        }
        "suspense" | "misterio" => {
            // interrogação
            line((0.5, 0.15), (0.5, 0.52), 0.09);
            line((0.5, 0.52), (0.72, 0.68), 0.09);
            line((0.72, 0.68), (0.55, 0.85), 0.09);
            dot(0.5, 0.93, 0.07);
        }
        "comedia" => {
            // smiley
            dot(0.36, 0.38, 0.06);
            dot(0.64, 0.38, 0.06);
            line((0.3, 0.55), (0.44, 0.68), 0.08);
            line((0.44, 0.68), (0.7, 0.55), 0.08);
        }
        "musical" => {
            // nota musical
            p.circle_filled(pt(0.38, 0.78), 0.12 * u, c);
            line((0.5, 0.74), (0.5, 0.18), 0.07);
            poly(&[(0.5, 0.18), (0.82, 0.28), (0.5, 0.4)]);
        }
        "ficcao cientifica" | "ficcao" | "fantasia" => {
            // planeta com anel
            p.circle_filled(pt(0.5, 0.55), 0.24 * u, c);
            line((0.18, 0.62), (0.82, 0.62), 0.06);
            line((0.22, 0.72), (0.78, 0.72), 0.06);
            dot(0.68, 0.4, 0.07);
        }
        "animacao" => {
            // play
            poly(&[(0.32, 0.15), (0.32, 0.85), (0.85, 0.5)]);
        }
        "documentario" | "biografia" | "classico" | "historia" => {
            // câmera de filme
            p.rect_filled(
                egui::Rect::from_min_max(pt(0.15, 0.3), pt(0.85, 0.7)),
                egui::CornerRadius::same(3),
                c,
            );
            let dk = egui::Color32::from_black_alpha(170);
            for &(x, y) in &[
                (0.28, 0.4), (0.44, 0.4), (0.6, 0.4), (0.76, 0.4),
                (0.28, 0.55), (0.44, 0.55), (0.6, 0.55), (0.76, 0.55),
            ] {
                p.circle_filled(pt(x, y), 0.04 * u, dk);
            }
        }
        "drama" | "guerra" => {
            // máscara de teatro (duas formas)
            p.circle_filled(pt(0.38, 0.5), 0.24 * u, c);
            p.circle_filled(pt(0.66, 0.56), 0.2 * u, c.gamma_multiply(0.7));
        }
        "esporte" => {
            // bola
            p.circle_stroke(
                pt(0.5, 0.5),
                0.32 * u,
                egui::Stroke::new(0.07 * u, c),
            );
            line((0.3, 0.32), (0.7, 0.68), 0.06);
            line((0.7, 0.32), (0.3, 0.68), 0.06);
        }
        "familia" => {
            // casa
            poly(&[(0.5, 0.1), (0.92, 0.5), (0.08, 0.5)]);
            p.rect_filled(
                egui::Rect::from_min_max(pt(0.24, 0.5), pt(0.76, 0.9)),
                egui::CornerRadius::same(2),
                c,
            );
        }
        _ => {
            // estrela de 4 pontas (default / "Para você")
            poly(&[
                (0.5, 0.05),
                (0.62, 0.38),
                (0.95, 0.5),
                (0.62, 0.62),
                (0.5, 0.95),
                (0.38, 0.62),
                (0.05, 0.5),
                (0.38, 0.38),
            ]);
        }
    }
}

/// Pill de gênero: pílula colorida com gradiente suave, brilho interno,
/// sombra e glow na cor do gênero no hover.
fn genre_pill(ui: &mut egui::Ui, key: &str, text: &str) -> egui::Response {
    let (bg, fg) = genre_style(key);
    let font = egui::FontId::proportional(18.5);
    let g = ui.painter().layout_no_wrap(text.to_string(), font.clone(), fg);
    let iw = 25.0;
    let h = 42.0;
    let size = egui::vec2(g.size().x + iw + 36.0, h);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
    let rad = egui::CornerRadius::same(21);
    // sombra e halo colorido
    ui.painter().rect_filled(
        rect.translate(egui::vec2(0.0, 3.0)),
        rad,
        egui::Color32::from_black_alpha(70),
    );
    if hov > 0.02 {
        ui.painter().rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(23),
            egui::Stroke::new(
                2.6_f32,
                egui::Color32::from_rgba_unmultiplied(
                    fg.r(),
                    fg.g(),
                    fg.b(),
                    (52.0 * hov) as u8,
                ),
            ),
            egui::StrokeKind::Outside,
        );
    }
    // base + faixa de brilho superior (sensação de gradiente/vidro)
    ui.painter().rect_filled(rect, rad, bg);
    let gloss = egui::Rect::from_min_max(
        egui::pos2(rect.min.x + 16.0, rect.min.y + 3.0),
        egui::pos2(rect.max.x - 16.0, rect.min.y + 9.0),
    );
    ui.painter().rect_filled(
        gloss,
        egui::CornerRadius::same(3),
        egui::Color32::from_white_alpha((12.0 + 12.0 * hov) as u8),
    );
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(1.2_f32, fg.gamma_multiply(0.55 + 0.25 * hov)),
        egui::StrokeKind::Inside,
    );
    paint_genre_icon(
        ui.painter(),
        key,
        egui::Rect::from_center_size(
            rect.min + egui::vec2(15.0 + iw / 2.0, h / 2.0),
            egui::vec2(iw, iw),
        ),
        fg,
    );
    let tpos = egui::pos2(
        rect.min.x + 14.0 + iw + 7.0,
        rect.center().y - g.size().y / 2.0 + 1.0,
    );
    ui.painter().galley(tpos, g, mix_color(fg, egui::Color32::WHITE, 0.15 + 0.15 * hov));
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// Rótulo bonito pra uma chave de gênero normalizada (sem acento/minúsculas):
/// tenta casar com KNOWN_GENRES, senão capitaliza a primeira letra.
fn genre_label(key: &str) -> String {
    let key = normalize_genre(key);
    for k in KNOWN_GENRES {
        if normalize_genre(k) == key {
            return (*k).to_string();
        }
    }
    let mut c = key.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn badge(ui: &mut egui::Ui, text: &str, bg: egui::Color32) {
    let g = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(11.0),
        egui::Color32::WHITE,
    );
    let size = g.size() + egui::vec2(15.0, 7.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let rad = egui::CornerRadius::same(5);
    ui.painter().rect_filled(rect, rad, bg);
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(30)),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        egui::pos2(rect.center().x - g.size().x * 0.5, rect.center().y - g.size().y * 0.5 + 0.5),
        g,
        egui::Color32::WHITE,
    );
}

fn badge_colored(ui: &mut egui::Ui, text: &str, bg: egui::Color32) {
    badge(ui, text, bg);
}

/// chip/pill de filtro estilo streaming: selecionado usa as cores de
/// destaque (gênero/áudio) com glow sutil; não selecionado é neutro escuro.
/// Retorna `clicked`.
fn filter_chip(
    ui: &mut egui::Ui,
    text: &str,
    selected: bool,
    accent_bg: egui::Color32,
    accent_fg: egui::Color32,
) -> bool {
    use egui::Color32 as C;
    let font = egui::FontId::proportional(13.5);
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, C::WHITE);
    let h = 34.0f32;
    let w = g.size().x + 30.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
    let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
    let rad = egui::CornerRadius::same(17);
    let (bg, fg, border) = if selected {
        (
            mix_color(accent_bg, C::WHITE, 0.05 * hov),
            mix_color(accent_fg, C::WHITE, 0.18 + 0.10 * hov),
            mix_color(accent_fg, C::WHITE, 0.10 + 0.18 * hov),
        )
    } else {
        (
            mix_color(C::from_rgb(25, 27, 42), C::from_rgb(42, 46, 68), hov),
            mix_color(C::from_rgb(196, 201, 222), C::WHITE, hov),
            mix_color(C::from_rgb(52, 56, 82), C::from_rgb(98, 106, 148), hov),
        )
    };
    if selected {
        ui.painter().rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(19),
            egui::Stroke::new(
                2.2_f32,
                C::from_rgba_unmultiplied(
                    accent_fg.r(),
                    accent_fg.g(),
                    accent_fg.b(),
                    (34.0 + 16.0 * hov) as u8,
                ),
            ),
            egui::StrokeKind::Outside,
        );
    }
    ui.painter().rect_filled(rect, rad, bg);
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(if selected { 1.4_f32 } else { 1.1 }, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        rect.center() - g.size() * 0.5 + egui::vec2(0.0, 1.0),
        g,
        fg,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// cores de chip a partir de uma cor de destaque: bg = accent sobre
/// fundo escuro, fg = accent clareado
fn chip_colors(accent: egui::Color32) -> (egui::Color32, egui::Color32) {
    let bg = mix_color(accent, egui::Color32::from_rgb(14, 15, 24), 0.70);
    let fg = mix_color(accent, egui::Color32::WHITE, 0.42);
    (bg, fg)
}

/// pill de ação ghost (sem preenchimento forte) — "Limpar", "↻ Atualizar"
fn ghost_pill(ui: &mut egui::Ui, text: &str) -> egui::Response {
    use egui::Color32 as C;
    let font = egui::FontId::proportional(13.5);
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, C::WHITE);
    let h = 38.0f32;
    let w = g.size().x + 36.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
    let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
    let bg = mix_color(C::from_rgb(28, 30, 46), C::from_rgb(50, 54, 78), hov);
    let rad = egui::CornerRadius::same(19);
    if hov > 0.02 {
        ui.painter().rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(21),
            egui::Stroke::new(
                2.0_f32,
                C::from_rgba_unmultiplied(255, 255, 255, (16.0 * hov) as u8),
            ),
            egui::StrokeKind::Outside,
        );
    }
    ui.painter().rect_filled(rect, rad, bg);
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(
            1.1_f32,
            mix_color(C::from_rgb(60, 64, 92), C::from_rgb(124, 132, 176), hov),
        ),
        egui::StrokeKind::Inside,
    );
    let fg = mix_color(C::from_rgb(206, 210, 228), C::WHITE, hov);
    ui.painter().galley(
        rect.center() - g.size() * 0.5 + egui::vec2(0.0, 1.0),
        g,
        fg,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// pill primário full-width (vermelho accent) — "APLICAR FILTROS"
fn accent_pill(ui: &mut egui::Ui, text: &str) -> egui::Response {
    use egui::Color32 as C;
    let w = ui.available_width();
    let h = 46.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
    let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
    let accent = C::from_rgb(229, 9, 20);
    let bg = mix_color(accent, C::from_rgb(252, 42, 58), hov);
    let rad = egui::CornerRadius::same(23);
    // sombra + glow externo
    ui.painter().rect_filled(
        rect.translate(egui::vec2(0.0, 4.0)),
        rad,
        C::from_black_alpha(80),
    );
    ui.painter().rect_stroke(
        rect.expand(3.0),
        egui::CornerRadius::same(26),
        egui::Stroke::new(
            3.5_f32,
            accent.gamma_multiply(0.28 + 0.22 * hov),
        ),
        egui::StrokeKind::Outside,
    );
    ui.painter().rect_filled(rect, rad, bg);
    // brilho superior
    let gloss = egui::Rect::from_min_max(
        egui::pos2(rect.min.x + 18.0, rect.min.y + 3.0),
        egui::pos2(rect.max.x - 18.0, rect.min.y + 11.0),
    );
    ui.painter().rect_filled(
        gloss,
        egui::CornerRadius::same(4),
        C::from_white_alpha((26.0 + 14.0 * hov) as u8),
    );
    let g = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(16.0),
        C::WHITE,
    );
    ui.painter().galley(
        rect.center() - g.size() * 0.5 + egui::vec2(0.0, 1.0),
        g,
        C::WHITE,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// botão de ação compacto em pílula (painel do carrossel, etc.)
fn mini_action_button(ui: &mut egui::Ui, text: &str, primary: bool) -> bool {
    let font = egui::FontId::proportional(13.0);
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, egui::Color32::WHITE);
    let h = 32.0;
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(g.size().x + 28.0, h),
        egui::Sense::click(),
    );
    let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
    let rad = egui::CornerRadius::same(16);
    let (bg, border) = if primary {
        (
            mix_color(
                egui::Color32::from_rgb(229, 9, 20),
                egui::Color32::from_rgb(252, 40, 56),
                hov,
            ),
            egui::Color32::from_rgba_unmultiplied(255, 130, 140, (140.0 + 80.0 * hov) as u8),
        )
    } else {
        (
            mix_color(
                egui::Color32::from_rgb(34, 37, 54),
                egui::Color32::from_rgb(56, 61, 88),
                hov,
            ),
            mix_color(
                egui::Color32::from_rgb(64, 69, 98),
                egui::Color32::from_rgb(122, 130, 172),
                hov,
            ),
        )
    };
    if primary {
        ui.painter().rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(18),
            egui::Stroke::new(
                2.5_f32,
                egui::Color32::from_rgba_unmultiplied(229, 9, 20, (30.0 + 30.0 * hov) as u8),
            ),
            egui::StrokeKind::Outside,
        );
    }
    ui.painter().rect_filled(rect, rad, bg);
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        rect.center() - g.size() * 0.5 + egui::vec2(0.0, 1.0),
        g,
        egui::Color32::WHITE,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// cabeçalho de seção da sidebar de filtros
fn filter_header(title: &str) -> egui::CollapsingHeader {
    egui::CollapsingHeader::new(
        egui::RichText::new(title)
            .size(13.0)
            .strong()
            .color(egui::Color32::from_rgb(226, 230, 244)),
    )
    .default_open(true)
}

/// título de página com barrinha accent e brilho lateral
fn page_heading(ui: &mut egui::Ui, title: &str) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(4.0, 24.0), egui::Sense::hover());
        paint_radial_glow(ui.painter(), r.center(), 14.0, 18.0, ACCENT_SOFT, 60);
        ui.painter()
            .rect_filled(r, egui::CornerRadius::same(2), ACCENT);
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(title)
                .size(23.0)
                .strong()
                .color(egui::Color32::from_rgb(242, 244, 252)),
        );
    });
}

/// largura que `dl_button` vai ocupar pro mesmo texto (mesma métrica
/// interna: ícone 15 + gap 7 + galley + padding 30, mín. 130)
fn dl_button_width(ui: &egui::Ui, text: &str) -> f32 {
    let clean = text.trim_start_matches('⬇').trim();
    let g = ui.painter().layout_no_wrap(
        clean.to_string(),
        egui::FontId::proportional(12.5),
        egui::Color32::WHITE,
    );
    (15.0 + 7.0 + g.size().x + 30.0).max(130.0)
}

/// largura que `ghost_pill` ocupa (galley + padding 26)
fn ghost_pill_width(ui: &egui::Ui, text: &str) -> f32 {
    let g = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(12.5),
        egui::Color32::WHITE,
    );
    g.size().x + 26.0
}

/// label de item "útil": não-vazio e não é só palavra genérica de
/// download ("Download", "»", "(Áudio Corrigido)" passa — é informativo)
fn meaningful_label(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let n = norm(t);
    let core: String = n.chars().filter(|c| c.is_alphanumeric()).collect();
    core.len() >= 3 && !matches!(core.as_str(), "download" | "torrent" | "magnet")
}

/// renderiza label opcional + specs de botões inline
fn specs_inner(
    ui: &mut egui::Ui,
    lead: Option<&str>,
    specs: &[(String, bool, String)],
    on_magnet: &mut impl FnMut(&str),
    on_link: &mut impl FnMut(&str),
) {
    use egui::Color32 as C;
    if let Some(l) = lead {
        ui.label(
            egui::RichText::new(l)
                .size(12.5)
                .strong()
                .color(C::from_rgb(220, 220, 228)),
        );
        ui.label(egui::RichText::new(":").size(12.5));
    }
    // o 1º magnet da fileira é o "primary" (preenchido); o resto ghost
    let mut primary_used = false;
    for (label, is_mag, url) in specs {
        if *is_mag {
            let primary = !primary_used;
            primary_used = true;
            if dl_button(ui, label, true, primary).clicked() {
                on_magnet(url);
            }
        } else if ghost_pill(ui, label).clicked() {
            on_link(url);
        }
        ui.add_space(4.0);
    }
}

/// Fileira "Episódio 01: [720p] [1080p]" — label à esquerda + botões.
/// Centraliza quando a fileira cabe numa linha; senão wrapped.
/// specs = (texto do botão, é magnet, url)
fn specs_row(
    ui: &mut egui::Ui,
    lead: Option<&str>,
    specs: &[(String, bool, String)],
    mut on_magnet: impl FnMut(&str),
    mut on_link: impl FnMut(&str),
) {
    if specs.is_empty() {
        // item só com texto (sem links) — mostra a linha como no post
        if let Some(l) = lead {
            ui.label(
                egui::RichText::new(l)
                    .size(12.5)
                    .strong()
                    .color(egui::Color32::from_rgb(220, 220, 228)),
            );
            ui.add_space(2.0);
        }
        return;
    }
    let mut row_w = 0.0f32;
    for (label, is_mag, _) in specs {
        row_w += (if *is_mag {
            dl_button_width(ui, label)
        } else {
            ghost_pill_width(ui, label)
        }) + 4.0;
    }
    let label_w = lead
        .map(|l| {
            ui.painter()
                .layout_no_wrap(
                    format!("{l}:"),
                    egui::FontId::proportional(12.5),
                    egui::Color32::WHITE,
                )
                .size()
                .x
                + 8.0
        })
        .unwrap_or(0.0);
    let total = row_w + label_w;
    let avail = ui.available_width();
    if total <= avail {
        let pad = ((avail - total) / 2.0).max(0.0);
        ui.horizontal(|ui| {
            ui.add_space(pad);
            specs_inner(ui, lead, specs, &mut on_magnet, &mut on_link);
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            specs_inner(ui, lead, specs, &mut on_magnet, &mut on_link);
        });
    }
    ui.add_space(2.0);
}

/// botão de download pill: fundo escuro, borda accent + glow no hover.
/// Largura automática (content-sized) — estilo streaming.
/// O texto dentro é a descrição do conteúdo magnet (qualidade/tamanho).
fn dl_button(
    ui: &mut egui::Ui,
    text: &str,
    enabled: bool,
    primary: bool,
) -> egui::Response {
    use egui::Color32 as C;
    let clean = text.trim_start_matches('⬇').trim().to_string();
    let font = egui::FontId::proportional(12.5);
    let g = ui
        .painter()
        .layout_no_wrap(clean, font, C::WHITE);
    let iw = 15.0_f32;
    let gap = 7.0_f32;
    let padx = 15.0_f32;
    let w = (iw + gap + g.size().x + padx * 2.0).max(130.0);
    let h = 34.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
    let hovered = enabled && response.hovered();
    let accent = C::from_rgb(229, 9, 20);

    // primary = primeiro magnet da fileira: preenchido com o accent,
    // os demais ficam em ghost escuro — hierarquia visual clara
    let bg = if !enabled {
        C::from_rgb(34, 34, 44)
    } else if primary {
        if hovered {
            C::from_rgb(245, 45, 60)
        } else {
            accent
        }
    } else if hovered {
        C::from_rgb(56, 30, 38)
    } else {
        C::from_rgb(33, 33, 45)
    };
    let rad = egui::CornerRadius::same((h * 0.5) as u8);
    ui.painter().rect_filled(rect, rad, bg);
    // glow externo no hover
    if hovered {
        ui.painter().rect_stroke(
            rect,
            rad,
            egui::Stroke::new(3.0_f32, accent.gamma_multiply(0.35)),
            egui::StrokeKind::Outside,
        );
    }
    let border = if hovered || (primary && enabled) {
        accent
    } else {
        C::from_rgb(78, 78, 100)
    };
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );

    let text_col = if enabled {
        C::WHITE
    } else {
        C::from_gray(100)
    };
    // grupo [ícone accent] texto, centralizado
    let content_w = iw + gap + g.size().x;
    let x0 = rect.center().x - content_w * 0.5;
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(x0 + iw * 0.5, rect.center().y),
        egui::vec2(iw, iw),
    );
    let icon_col = if enabled { accent } else { C::from_gray(100) };
    paint_icon(ui.painter(), Icon::Download, icon_rect, icon_col);
    ui.painter().galley(
        egui::pos2(x0 + iw + gap, rect.center().y - g.size().y * 0.5),
        g,
        text_col,
    );

    if enabled && hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Ícones vetoriais desenhados com o Painter (grade 24x24, line-art).
#[derive(Clone, Copy)]
enum Icon {
    Home,
    Search,
    Star,
    Download,
    Check,
    Back,
}

/// Desenha `kind` centralizado em `rect`, na cor `color`.
fn paint_icon(p: &egui::Painter, kind: Icon, rect: egui::Rect, color: egui::Color32) {
    let u = rect.width().min(rect.height()) / 24.0;
    let c = rect.center();
    let pt = |x: f32, y: f32| c + egui::vec2((x - 12.0) * u, (y - 12.0) * u);
    let stroke = egui::Stroke::new(2.0 * u, color);
    match kind {
        Icon::Home => {
            // telhado + corpo + porta
            p.add(egui::Shape::line(
                vec![pt(4.0, 11.0), pt(12.0, 4.0), pt(20.0, 11.0), pt(4.0, 11.0)],
                stroke,
            ));
            p.add(egui::Shape::line(
                vec![pt(6.0, 11.0), pt(6.0, 20.0), pt(18.0, 20.0), pt(18.0, 11.0)],
                stroke,
            ));
            p.add(egui::Shape::line(
                vec![pt(10.0, 20.0), pt(10.0, 14.5), pt(14.0, 14.5), pt(14.0, 20.0)],
                stroke,
            ));
        }
        Icon::Search => {
            p.circle_stroke(pt(10.0, 10.0), 6.2 * u, stroke);
            p.line_segment([pt(14.5, 14.5), pt(20.0, 20.0)], stroke);
        }
        Icon::Star => {
            // estrela de 5 pontas preenchida (polígono côncavo → PathShape)
            let mut points = Vec::with_capacity(10);
            for i in 0..10 {
                let ang = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let r = if i % 2 == 0 { 9.6 } else { 4.0 };
                points.push(c + egui::vec2(ang.cos() * r * u, ang.sin() * r * u));
            }
            p.add(egui::Shape::Path(egui::epaint::PathShape {
                points,
                closed: true,
                fill: color,
                stroke: egui::Stroke::NONE.into(),
            }));
        }
        Icon::Download => {
            // seta para baixo + bandeja
            p.add(egui::Shape::line(vec![pt(12.0, 3.5), pt(12.0, 13.0)], stroke));
            p.add(egui::Shape::line(
                vec![pt(7.0, 9.0), pt(12.0, 14.0), pt(17.0, 9.0)],
                stroke,
            ));
            p.add(egui::Shape::line(
                vec![pt(4.5, 20.0), pt(4.5, 16.0), pt(19.5, 16.0), pt(19.5, 20.0)],
                stroke,
            ));
        }
        Icon::Check => {
            p.add(egui::Shape::line(
                vec![pt(5.0, 12.5), pt(10.0, 17.5), pt(19.0, 7.0)],
                stroke,
            ));
        }
        Icon::Back => {
            // seta para a esquerda
            p.add(egui::Shape::line(vec![pt(20.0, 12.0), pt(9.5, 12.0)], stroke));
            p.add(egui::Shape::line(
                vec![pt(14.5, 6.5), pt(9.5, 12.0), pt(14.5, 17.5)],
                stroke,
            ));
        }
    }
}

/// Aba da top bar: pill com ícone + texto; selecionada usa gradiente accent
/// com brilho externo, inativas ficam em azul-ardósia com hover suave.
fn tab_button(ui: &mut egui::Ui, icon: Icon, label: &str, selected: bool) -> egui::Response {
    tab_button_ex(ui, icon, label, selected, true)
}

/// variante responsiva: `show_label = false` vira pílula só com ícone
/// (usada em janelas estreitas pra liberar o centro da top bar).
fn tab_button_ex(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    selected: bool,
    show_label: bool,
) -> egui::Response {
    // mede o texto primeiro para dimensionar o botão (funciona em layouts
    // horizontais, onde available_width() seria o resto da linha inteira)
    let icon_w = 17.0_f32;
    let gap = 8.0_f32;
    let font = egui::FontId::proportional(13.5);
    let probe = ui.painter().layout_no_wrap(
        label.to_string(),
        font.clone(),
        egui::Color32::WHITE,
    );
    let size = if show_label {
        egui::vec2(probe.size().x + icon_w + gap + 28.0, 34.0)
    } else {
        egui::vec2(38.0, 34.0)
    };
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let hov = ui.ctx().animate_bool(resp.id.with("hov"), resp.hovered());
    let rad = egui::CornerRadius::same(17);
    let (bg, fg, border) = if selected {
        (
            mix_color(
                egui::Color32::from_rgb(229, 9, 20),
                egui::Color32::from_rgb(255, 44, 58),
                hov * 0.7,
            ),
            egui::Color32::WHITE,
            egui::Color32::from_rgba_unmultiplied(255, 130, 140, 130),
        )
    } else {
        (
            mix_color(
                egui::Color32::from_rgb(24, 26, 40),
                egui::Color32::from_rgb(43, 47, 70),
                hov,
            ),
            mix_color(
                egui::Color32::from_rgb(200, 204, 224),
                egui::Color32::WHITE,
                hov,
            ),
            mix_color(
                egui::Color32::from_rgb(46, 50, 74),
                egui::Color32::from_rgb(96, 103, 144),
                hov,
            ),
        )
    };
    if selected {
        // sombra + glow vermelho difuso
        ui.painter().rect_filled(
            rect.translate(egui::vec2(0.0, 3.0)),
            rad,
            egui::Color32::from_black_alpha(75),
        );
        ui.painter().rect_stroke(
            rect.expand(2.5),
            egui::CornerRadius::same(20),
            egui::Stroke::new(
                3.0_f32,
                egui::Color32::from_rgba_unmultiplied(255, 36, 48, (38.0 + 20.0 * hov) as u8),
            ),
            egui::StrokeKind::Outside,
        );
    }
    ui.painter().rect_filled(rect, rad, bg);
    // brilho superior sutil (efeito vidro)
    ui.painter().rect_stroke(
        rect.shrink(0.6),
        rad,
        egui::Stroke::new(
            1.0_f32,
            if selected {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 38)
            } else {
                border
            },
        ),
        egui::StrokeKind::Inside,
    );
    if !selected {
        ui.painter().rect_stroke(
            rect,
            rad,
            egui::Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
    }
    // grupo [ícone] texto centralizado
    if show_label {
        let content_w = icon_w + gap + probe.size().x;
        let x0 = rect.center().x - content_w * 0.5;
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(x0 + icon_w * 0.5, rect.center().y),
            egui::vec2(icon_w, icon_w),
        );
        paint_icon(ui.painter(), icon, icon_rect, fg);
        let g = ui.painter().layout_no_wrap(label.to_string(), font, fg);
        ui.painter().galley(
            egui::pos2(x0 + icon_w + gap, rect.center().y - g.size().y * 0.5 + 1.0),
            g,
            fg,
        );
    } else {
        let icon_rect = egui::Rect::from_center_size(
            rect.center(),
            egui::vec2(icon_w, icon_w),
        );
        paint_icon(ui.painter(), icon, icon_rect, fg);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if show_label {
        resp
    } else {
        resp.on_hover_text(label)
    }
}

/// busca global com visual de pílula: ícone à esquerda, borda que acende
/// no foco e glow externo suave. Retorna a Response do TextEdit.
fn search_box(ui: &mut egui::Ui, text: &mut String, width: f32) -> egui::Response {
    use egui::{Color32 as C, Rect, pos2, vec2};
    let h = 36.0_f32;
    let (rect, _) = ui.allocate_exact_size(vec2(width, h), egui::Sense::hover());
    let edit_id = egui::Id::new("global_search_edit");
    let focused_now = ui.memory(|m| m.has_focus(edit_id));
    let hov_raw = ui.rect_contains_pointer(rect) || focused_now;
    let hov = ui.ctx().animate_bool(egui::Id::new("search_hov"), hov_raw);
    let focus = ui.ctx().animate_bool(egui::Id::new("search_focus"), focused_now);
    let rad = egui::CornerRadius::same(18);
    let bg = mix_color(
        mix_color(
            C::from_rgb(18, 20, 32),
            C::from_rgb(27, 30, 46),
            hov,
        ),
        C::from_rgb(34, 30, 42),
        focus,
    );
    let border = mix_color(
        mix_color(
            C::from_rgb(48, 52, 76),
            C::from_rgb(88, 95, 134),
            hov,
        ),
        C::from_rgb(229, 9, 20),
        focus,
    );
    if focus > 0.01 || hov > 0.01 {
        ui.painter().rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(20),
            egui::Stroke::new(
                3.0_f32,
                C::from_rgba_unmultiplied(
                    229,
                    9,
                    20,
                    (30.0 * hov + 55.0 * focus) as u8,
                ),
            ),
            egui::StrokeKind::Outside,
        );
    }
    ui.painter().rect_filled(rect, rad, bg);
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(1.0 + 0.4 * focus, border),
        egui::StrokeKind::Inside,
    );
    let icon_col = mix_color(
        mix_color(C::from_rgb(122, 128, 156), C::from_rgb(198, 204, 228), hov),
        C::from_rgb(255, 96, 108),
        focus,
    );
    paint_icon(
        ui.painter(),
        Icon::Search,
        Rect::from_center_size(pos2(rect.min.x + 20.0, rect.center().y), vec2(15.0, 15.0)),
        icon_col,
    );
    ui.put(
        Rect::from_min_max(
            pos2(rect.min.x + 35.0, rect.min.y + 2.0),
            pos2(rect.max.x - 10.0, rect.max.y - 2.0),
        ),
        egui::TextEdit::singleline(text)
            .id(edit_id)
            .frame(false)
            .margin(egui::Margin::symmetric(0, 4))
            .desired_width((width - 45.0).max(60.0))
            .hint_text(
                egui::RichText::new("Buscar títulos…")
                    .size(13.0)
                    .color(C::from_rgb(112, 118, 146)),
            )
            .text_color(C::from_rgb(238, 240, 248)),
    )
}

fn paint_refresh_icon(
    p: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    color: egui::Color32,
    angle: f32,
) {
    let start = angle - 0.5;
    let end = angle + 4.4;
    let n = 20usize;
    let mut pts = Vec::with_capacity(n + 1);
    for i in 0..=n {
        let a = start + (end - start) * i as f32 / n as f32;
        pts.push(center + egui::vec2(a.cos() * radius, a.sin() * radius));
    }
    let stroke = egui::Stroke::new(1.9_f32, color);
    let tip = *pts.last().unwrap();
    let tangent = egui::vec2(-end.sin(), end.cos());
    let back = -tangent;
    let nrm = egui::vec2(-tangent.y, tangent.x);
    let l = radius * 0.78;
    p.add(egui::Shape::line(pts, stroke));
    p.add(egui::Shape::line(
        vec![tip + back * l + nrm * l * 0.62, tip, tip + back * l - nrm * l * 0.62],
        stroke,
    ));
}

fn refresh_button_width(ui: &egui::Ui, label: &str) -> f32 {
    let g = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(13.0),
        egui::Color32::WHITE,
    );
    g.size().x + 47.0
}

/// Pinta o botão de atualizar num retângulo arbitrário (permite
/// centralizá-lo na top bar sem entrar no fluxo do layout).
fn paint_refresh_button(
    ui: &egui::Ui,
    rect: egui::Rect,
    label: &str,
    busy: bool,
    resp: &egui::Response,
) {
    use egui::{Color32 as C, pos2};
    let hov = ui
        .ctx()
        .animate_bool(resp.id.with("hov"), resp.hovered() || busy);
    let rad = egui::CornerRadius::same(18);
    let bg = mix_color(
        C::from_rgb(24, 26, 40),
        C::from_rgb(42, 46, 68),
        hov,
    );
    let border = if busy {
        C::from_rgba_unmultiplied(255, 86, 98, (150.0 + 70.0 * hov) as u8)
    } else {
        mix_color(C::from_rgb(50, 54, 78), C::from_rgb(110, 118, 160), hov)
    };
    if busy || hov > 0.02 {
        let t = ui.input(|i| i.time) as f32;
        let pulse = if busy { 0.6 + 0.4 * (t * 4.0).sin().abs() } else { 0.55 };
        ui.painter().rect_stroke(
            rect.expand(2.0),
            egui::CornerRadius::same(20),
            egui::Stroke::new(
                2.4_f32,
                C::from_rgba_unmultiplied(229, 9, 20, (46.0 * pulse * hov.max(0.45)) as u8),
            ),
            egui::StrokeKind::Outside,
        );
    }
    ui.painter().rect_filled(rect, rad, bg);
    ui.painter().rect_stroke(
        rect,
        rad,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let t = ui.input(|i| i.time) as f32;
    let icon_col = if busy {
        C::from_rgb(255, 100, 112)
    } else {
        mix_color(C::from_rgb(184, 190, 214), C::WHITE, hov)
    };
    paint_refresh_icon(
        ui.painter(),
        pos2(rect.min.x + 19.0, rect.center().y),
        6.4,
        icon_col,
        if busy { t * 4.6 } else { 0.0 },
    );
    let fg = mix_color(C::from_rgb(214, 218, 236), C::WHITE, hov);
    let g = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(13.0),
        fg,
    );
    ui.painter().galley(
        pos2(rect.min.x + 33.0, rect.center().y - g.size().y * 0.5 + 1.0),
        g,
        fg,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

/// Som de "concluído" — Asterisk do Windows via .NET, assíncrono
/// (retorna na hora, não bloqueia a UI).
fn play_done_sound() {
    let _ = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-c",
            "[System.Media.SystemSounds]::Asterisk.Play()",
        ])
        .spawn();
}

/// Barra de progresso customizada: o texto começa claro e vai escurecendo
/// para preto bem escuro conforme a barra passa por baixo dele.
fn progress_bar(ui: &mut egui::Ui, frac: f32, text: &str) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 24.0), egui::Sense::hover());
    let r = egui::CornerRadius::same(12);
    ui.painter()
        .rect_filled(rect, r, egui::Color32::from_rgb(24, 24, 34));
    let fw = (rect.width() * frac.clamp(0.0, 1.0)).max(6.0);
    let fill = egui::Rect::from_min_size(rect.min, egui::vec2(fw, rect.height()));
    ui.painter()
        .rect_filled(fill, r, egui::Color32::from_rgb(229, 9, 20));

    // texto desenhado duas vezes: claro no fundo todo, escuro só onde a
    // barra já passou (clip no retângulo preenchido)
    let pos = rect.center();
    let g_light = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(11.0),
        egui::Color32::from_rgb(215, 215, 225),
    );
    let g_dark = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(11.0),
        egui::Color32::from_rgb(14, 14, 20),
    );
    let off = pos - g_light.size() * 0.5;
    ui.painter()
        .with_clip_rect(rect)
        .galley(off, g_light, egui::Color32::WHITE);
    ui.painter()
        .with_clip_rect(fill)
        .galley(off, g_dark, egui::Color32::WHITE);
}

fn count_audio(catalog: &[Movie], a: AudioType) -> usize {
    catalog.iter().filter(|m| m.audio == a).count()
}

impl eframe::App for LauncherApp {
    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        self.save_prefs_now();
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // splash de abertura: logo centralizada por ~2.2s
        const SPLASH_SECS: f32 = 5.0;
        let splash_elapsed = self.splash_start.elapsed().as_secs_f32();
        if splash_elapsed < SPLASH_SECS {
            if self.splash_tex.is_none() {
                if let Ok(img) = image::load_from_memory(include_bytes!("../logo.png")) {
                    let rgba = img.to_rgba8();
                    let (w, h) = rgba.dimensions();
                    let ci = egui::ColorImage::from_rgba_unmultiplied(
                        [w as usize, h as usize],
                        rgba.as_raw(),
                    );
                    self.splash_tex = Some(ctx.load_texture(
                        "splash_logo",
                        ci,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
            // fade-in suave + fade-out nos últimos 450ms
            let fin = (splash_elapsed / 0.6).clamp(0.0, 1.0);
            let fin = fin * fin * (3.0 - 2.0 * fin);
            let fout = ((SPLASH_SECS - splash_elapsed) / 0.45).clamp(0.0, 1.0);
            let fade = fin.min(fout);
            // leve zoom de entrada na logo
            let zoom = 0.94 + 0.06 * fin;
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(egui::Color32::from_rgb(8, 9, 15)))
                .show(ctx, |ui| {
                    let full = ui.max_rect();
                    let cx = full.center().x;
                    let cy = full.center().y - full.height() * 0.04;
                    let pulse = 0.82 + 0.18 * (splash_elapsed * 1.6).sin();
                    // iluminação ambiente do fundo: halos vermelho e azul
                    paint_radial_glow(
                        ui.painter(),
                        egui::pos2(cx, cy),
                        full.width() * 0.42,
                        full.height() * 0.36,
                        egui::Color32::from_rgb(229, 9, 20),
                        (34.0 * pulse * fade) as u8,
                    );
                    paint_radial_glow(
                        ui.painter(),
                        egui::pos2(cx - full.width() * 0.18, cy),
                        full.width() * 0.30,
                        full.height() * 0.28,
                        egui::Color32::from_rgb(80, 60, 200),
                        (30.0 * fade) as u8,
                    );
                    // feixes de projetor atrás da logo
                    paint_projector_fx(ui, splash_elapsed, fade);
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() * 0.30);
                        if let Some(t) = &self.splash_tex {
                            let size = egui::vec2(560.0 * zoom, 224.0 * zoom);
                            ui.add(
                                egui::Image::new((t.id(), size))
                                    .tint(egui::Color32::WHITE.gamma_multiply(fade)),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("Comando Filmes")
                                    .size(44.0)
                                    .strong()
                                    .color(egui::Color32::WHITE.gamma_multiply(fade)),
                            );
                        }
                        ui.add_space(12.0);
                        // barra de carregamento fina com ponta luminosa
                        let (bar_rect, _) = ui.allocate_exact_size(
                            egui::vec2(240.0, 4.0),
                            egui::Sense::hover(),
                        );
                        let prog = (splash_elapsed / SPLASH_SECS).clamp(0.0, 1.0);
                        let bp = ui.painter();
                        bp.rect_filled(
                            bar_rect,
                            egui::CornerRadius::same(2),
                            egui::Color32::from_rgba_unmultiplied(
                                255,
                                255,
                                255,
                                (26.0 * fade) as u8,
                            ),
                        );
                        if prog > 0.01 {
                            let fill = egui::Rect::from_min_size(
                                bar_rect.min,
                                egui::vec2(bar_rect.width() * prog, bar_rect.height()),
                            );
                            bp.rect_filled(
                                fill,
                                egui::CornerRadius::same(2),
                                egui::Color32::from_rgba_unmultiplied(
                                    229,
                                    9,
                                    20,
                                    (255.0 * fade) as u8,
                                ),
                            );
                            let tip = egui::pos2(fill.max.x, fill.center().y);
                            paint_radial_glow(
                                bp,
                                tip,
                                22.0,
                                9.0,
                                ACCENT_SOFT,
                                (150.0 * fade) as u8,
                            );
                            bp.circle_filled(
                                tip,
                                2.6,
                                egui::Color32::from_rgba_unmultiplied(
                                    255,
                                    210,
                                    214,
                                    (255.0 * fade) as u8,
                                ),
                            );
                        }
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new("PREPARANDO A SUA BIBLIOTECA")
                                .size(12.0)
                                .color(egui::Color32::from_rgba_unmultiplied(
                                    196,
                                    200,
                                    222,
                                    (210.0 * fade) as u8,
                                )),
                        );
                    });
                });
            ctx.request_repaint_after(std::time::Duration::from_millis(33));
            return;
        }

        self.drain_bg();

        // prefetch de pôsteres: enfileira os ~800 primeiros da ordenação
        // da Home no loader — os cards pedem a imagem depois e saem de
        // disco/memória em vez de rede (1x por sessão, catalog carregado)
        if !self.poster_warm
            && self.loading_done
            && self.catalog.len() > 200
        {
            self.poster_warm = true;
            let urls: Vec<String> = self
                .home_order()
                .into_iter()
                .take(800)
                .filter_map(|i| self.catalog[i].poster.as_deref())
                .filter_map(crate::poster::normalize)
                .filter(|p| !crate::poster::is_suspect(p))
                .map(|p| p.replace("/w500/", "/w342/"))
                .collect();
            self.img_loader.warm(urls);
        }

        // avança a transição de página (0→1)
        let animating = self.anim_t < 1.0;
        if animating {
            let dt = ctx.input(|i| i.stable_dt);
            let dur = match self.anim_mode {
                AnimMode::Push => 0.30,
                AnimMode::Tab => 0.25,
                AnimMode::Pop => 0.20,
            };
            self.anim_t = (self.anim_t + dt / dur).min(1.0);
        }
        // durante a animação repinta todo frame (senão stable_dt pula
        // ~500ms e a transição inteira acontece num frame só — invisível)
        if animating
            || self.anim_t < 1.0
            || self.fan_dragging
            || (self.fan_goal - self.fan_pos).abs() > 0.001
            || self
                .row_scroll
                .values()
                .any(|&(c, d)| (c - d).abs() > 0.002)
            || matches!(self.page, Page::Home)
        {
            ctx.request_repaint();
        } else if matches!(self.page, Page::Genre(_) | Page::Detail(_)) {
            // página de gênero/detalhe tem ondas ambiente animadas —
            // 15fps basta pro glow lento sem travar a UI
            ctx.request_repaint_after(std::time::Duration::from_millis(66));
        } else {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }

        // roleta da Home: avança sozinha a cada ~4.5s rolando p/ direita
        // (goal decresce → cartas deslizam p/ direita, próxima vem da esquerda)
        if matches!(self.page, Page::Home) && !self.catalog.is_empty() {
            self.hero_dt += ctx.input(|i| i.stable_dt);
            if !self.fan_dragging && self.hero_dt >= FAN_PERIOD {
                self.hero_dt = 0.0;
                self.fan_goal -= 1.0;
            }
        }

        // ---- top bar ----
        self.refresh_autocomplete();
        let poster_res = self.poster_resolver(ctx);
        egui::TopBottomPanel::top("top")
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(11, 12, 19))
                    .inner_margin(egui::Margin::symmetric(14, 9)),
            )
            .show(ctx, |ui| {
                // fundo em gradiente + linha de luz inferior (desenhados antes
                // dos widgets para ficarem atrás deles)
                let full_top = ui.max_rect().expand2(egui::vec2(14.0, 9.0));
                {
                    let bgp = ui.painter().with_clip_rect(ctx.screen_rect());
                    paint_vertical_gradient(
                        &bgp,
                        full_top,
                        egui::Color32::from_rgb(16, 17, 28),
                        egui::Color32::from_rgb(8, 9, 15),
                    );
                    paint_radial_glow(
                        &bgp,
                        egui::pos2(full_top.center().x, full_top.max.y),
                        full_top.width() * 0.30,
                        12.0,
                        egui::Color32::from_rgb(229, 9, 20),
                        24,
                    );
                    bgp.line_segment(
                        [
                            full_top.left_bottom(),
                            full_top.right_bottom(),
                        ],
                        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(38, 42, 64)),
                    );
                }
                // botão "Atualizar catálogo" sempre no topo CENTRAL da
                // janela: posição recalculada a cada resize e rótulo/abas
                // adaptativos pra nunca colidir com busca ou navegação.
                let bar_rect = ui.max_rect();
                let screen_w = ctx.screen_rect().width();
                let dl_label = if self.downloads.is_empty() {
                    "Downloads".to_string()
                } else {
                    format!("Downloads ({})", self.downloads.len())
                };
                let upd_label_full = "Atualizar catálogo";
                let upd_label_short = "Atualizar";
                let tab_probe = |label: &str| {
                    ui.painter()
                        .layout_no_wrap(
                            label.to_string(),
                            egui::FontId::proportional(13.5),
                            egui::Color32::WHITE,
                        )
                        .size()
                        .x
                };
                // largura natural das abas com rótulo + logo/divisor
                let full_tabs_w = 57.0
                    + tab_probe("Início")
                    + tab_probe("Explorar")
                    + tab_probe("Favoritos")
                    + tab_probe(&dl_label)
                    + tab_probe("Baixados")
                    + 5.0 * 53.0
                    + 4.0 * 7.0;
                let center_x = bar_rect.center().x;
                let full_btn_w = refresh_button_width(ui, upd_label_full);
                let short_btn_w = refresh_button_width(ui, upd_label_short);
                let search_w = (screen_w * 0.24).clamp(150.0, 260.0);
                let search_left = bar_rect.max.x - search_w;
                let show_tab_labels = bar_rect.min.x + full_tabs_w
                    <= center_x - full_btn_w * 0.5 - 12.0;
                let use_full_label = center_x + full_btn_w * 0.5 + 12.0
                    <= search_left
                    && bar_rect.min.x + 280.0 <= center_x - full_btn_w * 0.5;
                let (upd_label, upd_w) = if use_full_label {
                    (upd_label_full, full_btn_w)
                } else {
                    (upd_label_short, short_btn_w)
                };
                let btn_rect = egui::Rect::from_center_size(
                    egui::pos2(center_x, bar_rect.center().y),
                    egui::vec2(upd_w, 36.0),
                );
                let busy = self.fetch_running;
                let refresh_resp = ui.interact(
                    btn_rect,
                    egui::Id::new("top_refresh_catalog"),
                    egui::Sense::click(),
                );
                paint_refresh_button(ui, btn_rect, upd_label, busy, &refresh_resp);
                let tip = if busy {
                    if self.loading_total > 0 {
                        format!(
                            "Atualizando catálogo… {} de {} páginas",
                            self.loading_pages, self.loading_total
                        )
                    } else {
                        "Conectando ao site do catálogo…".to_string()
                    }
                } else {
                    "Busca títulos novos no site e atualiza o catálogo em background"
                        .to_string()
                };
                let refresh_resp = refresh_resp.on_hover_text(tip);
                if refresh_resp.clicked() && !busy {
                    self.refresh_catalog();
                    ctx.request_repaint();
                }
                if busy {
                    ctx.request_repaint_after(std::time::Duration::from_millis(60));
                }

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    // logo: '>' play + '_' cursor (mesmo desenho do icon.ico)
                    let (logo_rect, _) = ui.allocate_exact_size(
                        egui::vec2(32.0, 32.0),
                        egui::Sense::hover(),
                    );
                    {
                        let p = ui.painter();
                        paint_radial_glow(
                            p,
                            logo_rect.center(),
                            30.0,
                            30.0,
                            egui::Color32::from_rgb(229, 9, 20),
                            52,
                        );
                        let lr = egui::CornerRadius::same(10);
                        p.rect_filled(
                            logo_rect,
                            lr,
                            egui::Color32::from_rgb(26, 28, 45),
                        );
                        p.rect_stroke(
                            logo_rect,
                            lr,
                            egui::Stroke::new(
                                1.0_f32,
                                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 42),
                            ),
                            egui::StrokeKind::Inside,
                        );
                        p.rect_stroke(
                            logo_rect.expand(1.5),
                            egui::CornerRadius::same(12),
                            egui::Stroke::new(
                                1.0_f32,
                                egui::Color32::from_rgba_unmultiplied(255, 60, 76, 55),
                            ),
                            egui::StrokeKind::Outside,
                        );
                        // coordenadas no espaço 512x512 do ícone, escaladas p/ o rect
                        let k = logo_rect.width() / 512.0;
                        let map = |x: f32, y: f32| {
                            logo_rect.min + egui::vec2(x * k, y * k)
                        };
                        // triângulo play (vermelho)
                        let tri = vec![
                            map(122.5, 161.0),
                            map(122.5, 351.0),
                            map(355.0, 256.0),
                        ];
                        p.add(egui::Shape::convex_polygon(
                            tri,
                            ACCENT,
                            egui::Stroke::NONE,
                        ));
                        // cursor '_' (branco)
                        p.rect_filled(
                            egui::Rect::from_min_max(map(345.0, 300.0), map(450.0, 334.0)),
                            egui::CornerRadius::same(2),
                            egui::Color32::from_rgb(244, 245, 252),
                        );
                    }
                    // divisor vertical sutil
                    let (div_r, _) = ui.allocate_exact_size(
                        egui::vec2(1.0, 24.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(
                        div_r,
                        egui::CornerRadius::same(1),
                        egui::Color32::from_rgb(44, 48, 72),
                    );
                    ui.add_space(3.0);
                if tab_button_ex(ui, Icon::Home, "Início", matches!(self.page, Page::Home), show_tab_labels).clicked() {
                    self.go_page(Page::Home, AnimMode::Tab, None);
                    ctx.request_repaint();
                }
                if tab_button_ex(ui, Icon::Search, "Explorar", matches!(self.page, Page::Explore), show_tab_labels).clicked() {
                    self.go_page(Page::Explore, AnimMode::Tab, None);
                    // entrar no Explorar dispara o sync do catálogo em background
                    self.maybe_sync_catalog();
                    ctx.request_repaint();
                }
                if tab_button_ex(ui, Icon::Star, "Favoritos", matches!(self.page, Page::Favorites), show_tab_labels).clicked() {
                    self.go_page(Page::Favorites, AnimMode::Tab, None);
                    ctx.request_repaint();
                }
                if tab_button_ex(ui, Icon::Download, &dl_label, matches!(self.page, Page::Downloads), show_tab_labels).clicked() {
                    self.go_page(Page::Downloads, AnimMode::Tab, None);
                    ctx.request_repaint();
                }
                if tab_button_ex(ui, Icon::Check, "Baixados", matches!(self.page, Page::Downloaded), show_tab_labels).clicked() {
                    self.go_page(Page::Downloaded, AnimMode::Tab, None);
                    ctx.request_repaint();
                }

                // busca global (vai para pending_filters, aplicada com "Aplicar filtros")
                // + autocomplete com capas dos títulos correspondentes
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let sw = search_w.min(ui.available_width().max(132.0));
                    let mut s = self.pending_filters.search.clone();
                    let resp = search_box(ui, &mut s, sw);
                    if resp.changed() {
                        self.pending_filters.search = s.clone();
                    }
                    let popup_id = ui.id().with("search_ac");
                    if (resp.changed() || resp.gained_focus()) && !s.is_empty() {
                        ui.memory_mut(|m| m.open_popup(popup_id));
                    }
                    if s.is_empty() {
                        ui.memory_mut(|m| m.close_popup());
                    }

                    let mut pick: Option<(usize, egui::Rect)> = None;
                    if !self.ac_results.is_empty() {
                        let ac = self.ac_results.clone();
                        egui::popup::popup_below_widget(
                            ui,
                            popup_id,
                            &resp,
                            egui::popup::PopupCloseBehavior::CloseOnClickOutside,
                            |ui| {
                                ui.set_min_width(320.0);
                                let row_h = 58.0_f32;
                                egui::ScrollArea::vertical()
                                    .id_salt("ac_list")
                                    .max_height(row_h * 10.0)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        for &ci in &ac {
                                            let m = &self.catalog[ci];
                                            let (row_rect, rresp) = ui
                                                .allocate_exact_size(
                                                    egui::vec2(
                                                        ui.available_width(),
                                                        row_h,
                                                    ),
                                                    egui::Sense::click(),
                                                );
                                            if rresp.hovered() {
                                                ui.painter().rect_filled(
                                                    row_rect,
                                                    egui::CornerRadius::same(6),
                                                    egui::Color32::from_rgb(
                                                        40, 40, 58,
                                                    ),
                                                );
                                            }
                                            let builder = egui::UiBuilder::new()
                                                .max_rect(row_rect.shrink2(egui::vec2(6.0, 3.0)));
                                            ui.allocate_new_ui(builder, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x =
                                                            10.0;
                                                        if let Some(p) = poster_res.resolve(m) {
                                                            let url =
                                                                p.replace("/w500/", "/w154/");
                                                            ui.add(
                                                                egui::Image::new(
                                                                    url.as_str(),
                                                                )
                                                                .fit_to_exact_size(
                                                                    egui::vec2(36.0, 54.0),
                                                                )
                                                                .corner_radius(
                                                                    egui::CornerRadius::same(4),
                                                                ),
                                                            );
                                                        } else {
                                                            ui.allocate_space(egui::vec2(
                                                                36.0, 54.0,
                                                            ));
                                                        }
                                                        ui.vertical(|ui| {
                                                            ui.add_space(2.0);
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(&m.title)
                                                                        .size(13.0)
                                                                        .strong()
                                                                        .color(
                                                                            egui::Color32::WHITE,
                                                                        ),
                                                                )
                                                                .truncate(),
                                                            );
                                                            let mut meta = String::new();
                                                            if let Some(y) = m.year {
                                                                meta.push_str(&format!("{y}"));
                                                            }
                                                            if let Some(r) = m.imdb {
                                                                if !meta.is_empty() {
                                                                    meta.push_str("  •  ");
                                                                }
                                                                meta.push_str(&format!(
                                                                    "IMDb {r:.1}"
                                                                ));
                                                            }
                                                            if !meta.is_empty() {
                                                                ui.label(
                                                                    egui::RichText::new(meta)
                                                                        .size(11.0)
                                                                        .color(
                                                                            egui::Color32::from_gray(
                                                                                150,
                                                                            ),
                                                                        ),
                                                                );
                                                            }
                                                        });
                                                    });
                                                },
                                            );
                                            if rresp.clicked() {
                                                pick = Some((ci, row_rect));
                                            }
                                        }
                                    });
                            },
                        );
                    }
                    if let Some((ci, rect)) = pick {
                        ui.memory_mut(|m| m.close_popup());
                        self.go_page(
                            Page::Detail(self.catalog[ci].clone()),
                            AnimMode::Push,
                            Some(rect),
                        );
                    }
                });
            });
        });
// ---- rail de navegação lateral (só janela larga) ----
        // ícones finos à esquerda — libera a top bar e parece app
        if ctx.screen_rect().width() > 1180.0 {
            egui::SidePanel::left("navrail")
                .exact_width(58.0)
                .resizable(false)
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(11, 12, 19))
                        .inner_margin(egui::Margin::symmetric(8, 10)),
                )
                .show(ctx, |ui| {
                    let full_rail = ui.max_rect().expand2(egui::vec2(8.0, 10.0));
                    {
                        let rp = ui.painter().with_clip_rect(ctx.screen_rect());
                        paint_vertical_gradient(
                            &rp,
                            full_rail,
                            egui::Color32::from_rgb(15, 16, 27),
                            egui::Color32::from_rgb(8, 9, 15),
                        );
                        rp.line_segment(
                            [full_rail.right_top(), full_rail.right_bottom()],
                            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(36, 40, 62)),
                        );
                    }
                    ui.add_space(4.0);
                    let entries: [(Icon, &str, Page); 5] = [
                        (Icon::Home, "Início", Page::Home),
                        (Icon::Search, "Explorar", Page::Explore),
                        (Icon::Star, "Favoritos", Page::Favorites),
                        (Icon::Download, "Downloads", Page::Downloads),
                        (Icon::Check, "Baixados", Page::Downloaded),
                    ];
                    for (icon, label, page) in entries {
                        let sel = matches!(
                            (&self.page, &page),
                            (Page::Home, Page::Home)
                                | (Page::Explore, Page::Explore)
                                | (Page::Favorites, Page::Favorites)
                                | (Page::Downloads, Page::Downloads)
                                | (Page::Downloaded, Page::Downloaded)
                        );
                        let (r, resp) = ui.allocate_exact_size(
                            egui::vec2(42.0, 42.0),
                            egui::Sense::click(),
                        );
                        let hov = ui
                            .ctx()
                            .animate_bool(resp.id.with("hov"), resp.hovered());
                        let rr = egui::Rect::from_center_size(
                            r.center(),
                            egui::vec2(42.0, 42.0),
                        );
                        let rad = egui::CornerRadius::same(13);
                        if sel {
                            paint_radial_glow(
                                ui.painter(),
                                rr.center(),
                                31.0,
                                31.0,
                                ACCENT,
                                42,
                            );
                            ui.painter().rect_filled(
                                rr,
                                rad,
                                egui::Color32::from_rgba_unmultiplied(
                                    ACCENT.r(),
                                    ACCENT.g(),
                                    ACCENT.b(),
                                    (40.0 + 10.0 * hov) as u8,
                                ),
                            );
                            ui.painter().rect_stroke(
                                rr,
                                rad,
                                egui::Stroke::new(
                                    1.0_f32,
                                    egui::Color32::from_rgba_unmultiplied(255, 96, 108, 115),
                                ),
                                egui::StrokeKind::Inside,
                            );
                            // barrinha indicadora à esquerda do rail
                            let ind = egui::Rect::from_min_size(
                                egui::pos2(full_rail.min.x + 2.0, rr.center().y - 11.0),
                                egui::vec2(3.0, 22.0),
                            );
                            paint_radial_glow(
                                ui.painter(),
                                ind.center(),
                                11.0,
                                18.0,
                                ACCENT_SOFT,
                                95,
                            );
                            ui.painter().rect_filled(
                                ind,
                                egui::CornerRadius::same(2),
                                egui::Color32::from_rgb(255, 86, 98),
                            );
                        } else if hov > 0.01 {
                            ui.painter().rect_filled(
                                rr,
                                rad,
                                egui::Color32::from_white_alpha((15.0 * hov) as u8),
                            );
                        }
                        let icon_col = if sel {
                            egui::Color32::from_rgb(255, 92, 104)
                        } else {
                            mix_color(
                                egui::Color32::from_rgb(140, 146, 172),
                                egui::Color32::from_rgb(238, 240, 250),
                                hov,
                            )
                        };
                        paint_icon(ui.painter(), icon, rr.shrink(11.0), icon_col);
                        if resp.hovered() {
                            resp.clone().on_hover_text(label);
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            self.go_page(page, AnimMode::Tab, None);
                            ctx.request_repaint();
                        }
                        ui.add_space(5.0);
                    }
                });
        }

        // ---- SidePanel de filtros (só Explore e Favorites) ----
        let show_filters = matches!(self.page, Page::Explore | Page::Favorites);
        if show_filters {
            let panel_id = match self.page {
                Page::Explore => egui::Id::new("filters_explore"),
                Page::Favorites => egui::Id::new("filters_favorites"),
                _ => egui::Id::new("filters_default"),
            };
            egui::SidePanel::left(panel_id)
                .resizable(true)
                .default_width(252.0)
                .frame(
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(12, 13, 21))
                        .inner_margin(egui::Margin::symmetric(12, 12)),
                )
                .show(ctx, |ui| {
                    page_heading(ui, "Filtros");
                    ui.add_space(4.0);
                    self.sidebar(ui);
                });
        }

        // ---- conteúdo central com transição animada ----
        egui::CentralPanel::default().show(ctx, |ui| {
            let t = self.anim_t;
            // easing: Push = ease-out cúbico (zoom rápido), demais = smoothstep
            let e = if self.anim_mode == AnimMode::Push {
                1.0 - (1.0 - t).powi(3)
            } else {
                t * t * (3.0 - 2.0 * t)
            };
            let panel = ui.max_rect();
            // slide sutil para cima (menos pro Push, onde domina o zoom)
            let slide = if self.anim_mode == AnimMode::Push {
                0.0
            } else {
                (1.0 - e) * 26.0
            };
            let builder = egui::UiBuilder::new()
                .max_rect(panel.translate(egui::vec2(0.0, slide)));
            let mut push_clip = egui::Rect::NOTHING;
            ui.allocate_new_ui(builder, |ui| {
                if self.anim_mode == AnimMode::Push {
                    // "zoom": o retângulo do card cresce até cobrir a página
                    let origin = self.anim_origin.unwrap_or_else(|| {
                        egui::Rect::from_center_size(
                            panel.center(),
                            egui::vec2(60.0, 90.0),
                        )
                    });
                    let lerp = |a: f32, b: f32| a + (b - a) * e;
                    let clip = egui::Rect::from_min_max(
                        egui::pos2(lerp(origin.min.x, panel.min.x), lerp(origin.min.y, panel.min.y)),
                        egui::pos2(lerp(origin.max.x, panel.max.x), lerp(origin.max.y, panel.max.y)),
                    )
                    .intersect(panel);
                    ui.set_clip_rect(clip);
                    push_clip = clip;
                }
                self.page_body(ui);
                // "blur" fosco sobre o quadrado em maximização:
                // véu escuro que dissolve conforme a expansão termina
                if push_clip != egui::Rect::NOTHING {
                    let rem = 1.0 - e;
                    let a = (rem * 130.0) as u8;
                    if a > 0 {
                        ui.painter().rect_filled(
                            push_clip,
                            egui::CornerRadius::same(18),
                            egui::Color32::from_black_alpha(a),
                        );
                        ui.painter().rect_stroke(
                            push_clip,
                            egui::CornerRadius::same(18),
                            egui::Stroke::new(
                                1.5_f32,
                                egui::Color32::from_rgba_unmultiplied(229, 9, 20, (rem * 170.0) as u8),
                            ),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            });
            // overlay de fade: escurece o fundo no início da transição
            let fade_a = ((1.0 - e) * 150.0) as u8;
            if fade_a > 0 {
                ui.painter().rect_filled(
                    panel,
                    egui::CornerRadius::ZERO,
                    egui::Color32::from_black_alpha(fade_a),
                );
            }
        });

        // ---- feedback global da atualização do catálogo ----
        self.draw_sync_feedback(ctx);

        // ---- toast: pill escura com barra accent + slide-in ----
        if let Some((msg, t0)) = &self.toast {
            let age = t0.elapsed().as_secs_f32();
            // ease-out cúbico nos primeiros 280ms
            let k = (age / 0.28).min(1.0);
            let e = 1.0 - (1.0 - k).powi(3);
            let slide = (1.0 - e) * 26.0;
            let alpha = (e * 255.0) as u8;
            egui::Area::new(egui::Id::new("toast"))
                .anchor(
                    egui::Align2::CENTER_BOTTOM,
                    egui::vec2(0.0, -30.0 - slide),
                )
                .show(ctx, |ui| {
                    let icon = if msg.contains("conclu") {
                        "✓"
                    } else if msg.contains("erro")
                        || msg.contains("falha")
                        || msg.contains("não possui")
                    {
                        "!"
                    } else {
                        "✦"
                    };
                    let g = ui.painter().layout_no_wrap(
                        msg.clone(),
                        egui::FontId::proportional(13.5),
                        egui::Color32::WHITE,
                    );
                    let ig = ui.painter().layout_no_wrap(
                        icon.to_string(),
                        egui::FontId::proportional(14.0),
                        ACCENT,
                    );
                    let w = g.size().x + ig.size().x + 44.0;
                    let h = 38.0;
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(w, h),
                        egui::Sense::hover(),
                    );
                    let p = ui.painter();
                    let bg = egui::Color32::from_rgba_unmultiplied(
                        18, 18, 26, (alpha as f32 * 0.94) as u8,
                    );
                    p.rect_filled(
                        rect,
                        egui::CornerRadius::same(19),
                        bg,
                    );
                    // barra accent à esquerda
                    p.rect_filled(
                        egui::Rect::from_min_size(
                            rect.min,
                            egui::vec2(4.0, h),
                        ),
                        egui::CornerRadius::same(2),
                        egui::Color32::from_rgba_unmultiplied(
                            ACCENT.r(),
                            ACCENT.g(),
                            ACCENT.b(),
                            alpha,
                        ),
                    );
                    let cy = rect.center().y;
                    p.galley(
                        egui::pos2(rect.min.x + 14.0, cy - ig.size().y / 2.0),
                        ig.clone(),
                        egui::Color32::from_rgba_unmultiplied(
                            ACCENT.r(),
                            ACCENT.g(),
                            ACCENT.b(),
                            alpha,
                        ),
                    );
                    p.galley(
                        egui::pos2(
                            rect.min.x + 14.0 + ig.size().x + 8.0,
                            cy - g.size().y / 2.0,
                        ),
                        g,
                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
                    );
                });
            // repinta durante a animação de entrada
            if age < 0.35 {
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lite(genres: &[&str]) -> MovieLite {
        MovieLite {
            id: 1,
            title: "Teste".into(),
            title_orig: None,
            year: Some(2024),
            imdb: Some(7.0),
            genres: genres.iter().map(|s| s.to_string()).collect(),
            qualities: vec!["1080p".into()],
            audio: AudioType::Dublado,
            is_series: false,
            date: "2024-01-01".into(),
            link: "https://exemplo/1".into(),
            search_text: String::new(),
        }
    }

    #[test]
    fn lite_filter_uses_canonical_genres() {
        let favs = HashMap::new();
        let m = lite(&["drama. romance", "ficcao-cientifica", "terro"]);
        for label in ["Romance", "Ficção Científica", "Terror"] {
            let f = Filters {
                genres: vec![label.to_string()],
                ..Filters::default()
            };
            assert!(
                lite_movie_matches(&m, &f, &favs, None),
                "filtro {label} deveria casar"
            );
        }
        let f = Filters {
            genres: vec!["Faroeste".to_string()],
            ..Filters::default()
        };
        assert!(!lite_movie_matches(&m, &f, &favs, None));
    }

    #[test]
    fn merged_subgenre_rules_are_normalized_and_unique() {
        let rules = sub_genre_rules("terror", true);
        let mut labels = HashSet::new();
        for (label, kws) in &rules {
            assert!(
                labels.insert(norm(label)),
                "rótulo duplicado: {label}"
            );
            for k in kws {
                assert_eq!(*k, genre::fold(&k.replace('-', " ").replace('_', " ")));
                assert!(!k.contains('á') && !k.contains('ç') && !k.contains('ã'));
            }
        }
        let sobrenatural: Vec<&(&'static str, Vec<String>)> = rules
            .iter()
            .filter(|(l, _)| norm(l) == "sobrenatural")
            .collect();
        assert_eq!(sobrenatural.len(), 1);
        let kws = &sobrenatural[0].1;
        assert!(kws.contains(&"sobrenatural".to_string()));
        // keyword acentuada "demônio" das regras antigas vira "demonio"
        assert!(kws.contains(&"demonio".to_string()));
        // regra de série e de filme fundidas: keywords das duas presentes
        assert!(kws.contains(&"fantasma".to_string()));
        assert!(kws.contains(&"haunting".to_string()));
        let found = rules
            .iter()
            .find(|(l, _)| norm(l) == "found footage")
            .expect("Found footage");
        assert!(found.1.contains(&"found footage".to_string()));
    }
}
