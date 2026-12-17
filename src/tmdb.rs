//! Cliente TMDB: enriquece filmes com gêneros oficiais + keywords
//! (equivalente IMDb) pra classificação precisa de sub-gêneros.
//! Cache persistente em `ComandoLauncher/tmdb_cache.json`.

use crate::model::Movie;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const API: &str = "https://api.themoviedb.org/3";

/// Token ofuscado em compile-time (obfstr): não aparece como texto plano
/// no binário — só é reconstruído em runtime. NÃO é criptografia real:
/// um invasor determinado ainda pode extraí-lo do processo, mas impede
/// roubo casual via `strings`/hex editor/grep no exe ou no código-fonte.
fn token() -> String {
    obfstr::obfstr!("eyJhbGciOiJIUzI1NiJ9.eyJhdWQiOiJjNjU5YWE5MjMzNmRiM2VlYjFhMmMzMTJmMjIyMDg1NSIsIm5iZiI6MTc5MDMyMDExNC45NCwic3ViIjoiNmFiNjFkZjJlOWQwY2MwYjZjOTc2MGZiIiwic2NvcGVzIjpbImFwaV9yZWFkIl0sInZlcnNpb24iOjF9.6nW1jh7rotRA6LGE1vHYZOdg6SjmkwPLG4qp2ZIahlw").to_string()
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TmdbInfo {
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// caminho relativo do pôster no TMDB ("/abc.jpg")
    #[serde(default)]
    pub poster_path: Option<String>,
    /// true quando a busca já tentou capturar o pôster (caches antigos
    /// só tinham gêneros/keywords e ficam com false para re-buscar)
    #[serde(default)]
    pub poster_checked: bool,
}

fn dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    exe.parent()
        .unwrap_or(&exe)
        .join("ComandoLauncher")
}

fn cache_path() -> PathBuf {
    dir().join("tmdb_cache.json")
}

fn cache() -> &'static Mutex<HashMap<String, TmdbInfo>> {
    static C: OnceLock<Mutex<HashMap<String, TmdbInfo>>> = OnceLock::new();
    C.get_or_init(|| {
        let p = cache_path();
        let map = std::fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Mutex::new(map)
    })
}

static MISSES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static LAST_SAVE: OnceLock<Mutex<Instant>> = OnceLock::new();

fn misses() -> &'static Mutex<HashSet<String>> {
    MISSES.get_or_init(|| Mutex::new(HashSet::new()))
}

fn client() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(12))
            .build()
            .unwrap_or_default()
    })
}

/// IMDb id (ttXXXXXXXX) extraído da URL do filme.
pub fn imdb_id(m: &Movie) -> Option<String> {
    let u = m.imdb_url.as_deref()?;
    let b = u.as_bytes();
    for i in 0..b.len().saturating_sub(9) {
        if &b[i..i + 2] == b"tt" {
            let digits = b[i + 2..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            if digits >= 7 {
                return Some(u[i..i + 2 + digits.min(8)].to_string());
            }
        }
    }
    None
}

/// Chave de cache: imdb_id quando existe, senão título+ano.
fn key(m: &Movie) -> String {
    imdb_id(m).unwrap_or_else(|| format!("s:{}|{:?}", m.title.to_lowercase(), m.year))
}

fn norm(s: &str) -> String {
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

fn urlenc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn get(path: &str) -> Option<serde_json::Value> {
    let url = format!("{API}{path}");
    let v: serde_json::Value = client()
        .get(&url)
        .bearer_auth(token())
        .send()
        .ok()?
        .json()
        .ok()?;
    Some(v)
}

fn title_key(s: &str) -> String {
    norm(s)
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Escolhe o resultado mais provável do TMDB entre os retornados pela
/// busca (título/ano/popularidade), evitando pegar sequências erradas.
fn pick_result<'a>(results: &'a [serde_json::Value], m: &Movie) -> Option<&'a serde_json::Value> {
    let wants: Vec<String> = [Some(m.title.as_str()), m.title_orig.as_deref()]
        .into_iter()
        .flatten()
        .map(title_key)
        .filter(|s| !s.is_empty())
        .collect();
    let mut best: Option<(i32, &serde_json::Value)> = None;
    for (idx, r) in results.iter().enumerate() {
        let name = r
            .get("title")
            .or_else(|| r.get("name"))
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let orig = r
            .get("original_title")
            .or_else(|| r.get("original_name"))
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let names: Vec<String> = [name, orig]
            .into_iter()
            .map(title_key)
            .filter(|s| !s.is_empty())
            .collect();
        let mut score = 0i32;
        if names.iter().any(|n| wants.iter().any(|w| w == n)) {
            score += 120;
        } else if names.iter().any(|n| {
            wants
                .iter()
                .any(|w| n.contains(w.as_str()) || w.contains(n.as_str()))
        }) {
            score += 55;
        }
        let rel = r
            .get("release_date")
            .or_else(|| r.get("first_air_date"))
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let ry: Option<u16> = rel.get(0..4).and_then(|y| y.parse().ok());
        match (m.year, ry) {
            (Some(wy), Some(ry)) => {
                let d = (wy as i32 - ry as i32).abs();
                score += if d == 0 {
                    80
                } else if d <= 1 {
                    30
                } else if d <= 2 {
                    5
                } else {
                    -40
                };
            }
            (None, Some(_)) => score += 5,
            _ => {}
        }
        let pop = r
            .get("popularity")
            .and_then(|p| p.as_f64())
            .unwrap_or(0.0);
        score += (pop.min(100.0) / 10.0) as i32;
        score -= idx as i32;
        if best.as_ref().is_none_or(|(bs, _)| score > *bs) {
            best = Some((score, r));
        }
    }
    best.map(|(_, r)| r)
}

fn parse_details(v: &serde_json::Value, is_tv: bool) -> TmdbInfo {
    let mut info = TmdbInfo {
        poster_checked: true,
        ..Default::default()
    };
    if let Some(gs) = v.get("genres").and_then(|g| g.as_array()) {
        for g in gs {
            if let Some(n) = g.get("name").and_then(|n| n.as_str()) {
                info.genres.push(n.to_string());
            }
        }
    }
    let kw_arr = if is_tv {
        v.get("keywords")
            .and_then(|k| k.get("results"))
            .and_then(|k| k.as_array())
    } else {
        v.get("keywords")
            .and_then(|k| k.get("keywords"))
            .and_then(|k| k.as_array())
    };
    if let Some(ks) = kw_arr {
        for k in ks {
            if let Some(n) = k.get("name").and_then(|n| n.as_str()) {
                info.keywords.push(n.to_string());
            }
        }
    }
    info.poster_path = v
        .get("poster_path")
        .and_then(|p| p.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    info
}

fn fetch_details(id: u64, is_tv: bool) -> Option<TmdbInfo> {
    let ep = if is_tv { "tv" } else { "movie" };
    let v = get(&format!(
        "/{ep}/{id}?append_to_response=keywords&language=pt-BR"
    ))?;
    Some(parse_details(&v, is_tv))
}

fn search_title(m: &Movie, is_tv: bool) -> Option<TmdbInfo> {
    let ep = if is_tv { "tv" } else { "movie" };
    for query in [Some(m.title.as_str()), m.title_orig.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
    {
        for with_year in [true, false] {
            if with_year && m.year.is_none() {
                continue;
            }
            let mut q = format!(
                "/search/{ep}?query={}&language=pt-BR&include_adult=false",
                urlenc(query)
            );
            if with_year {
                let y = m.year.unwrap();
                if is_tv {
                    q.push_str(&format!("&first_air_date_year={y}"));
                } else {
                    q.push_str(&format!("&year={y}"));
                }
            }
            let Some(v) = get(&q) else { continue };
            let Some(arr) = v.get("results").and_then(|r| r.as_array()) else {
                continue;
            };
            if arr.is_empty() {
                continue;
            }
            let Some(pick) = pick_result(arr, m) else { continue };
            let Some(id) = pick.get("id").and_then(|x| x.as_u64()) else {
                continue;
            };
            if let Some(info) = fetch_details(id, is_tv) {
                return Some(info);
            }
        }
    }
    None
}

/// Resolve imdb_id ou busca por título+ano → id do TMDB; depois busca
/// detalhes com keywords anexadas e o pôster oficial.
fn fetch(m: &Movie) -> Option<TmdbInfo> {
    if let Some(id) = imdb_id(m) {
        if let Some(v) = get(&format!(
            "/find/{id}?external_source=imdb_id&language=pt-BR"
        )) {
            let kinds: [(&str, bool); 2] = if m.is_series {
                [("tv_results", true), ("movie_results", false)]
            } else {
                [("movie_results", false), ("tv_results", true)]
            };
            for (ptr, is_tv) in kinds {
                let Some(arr) = v.get(ptr).and_then(|r| r.as_array()) else {
                    continue;
                };
                if arr.is_empty() {
                    continue;
                }
                let Some(pick) = pick_result(arr, m) else { continue };
                let Some(tid) = pick.get("id").and_then(|x| x.as_u64()) else {
                    continue;
                };
                if let Some(info) = fetch_details(tid, is_tv) {
                    return Some(info);
                }
            }
        }
    }
    let kinds: [bool; 2] = if m.is_series {
        [true, false]
    } else {
        [false, true]
    };
    for is_tv in kinds {
        if let Some(info) = search_title(m, is_tv) {
            return Some(info);
        }
    }
    None
}

fn save_throttled() {
    let last = LAST_SAVE.get_or_init(|| Mutex::new(Instant::now() - Duration::from_secs(60)));
    let mut l = last.lock().unwrap();
    if l.elapsed() < Duration::from_secs(10) {
        return;
    }
    *l = Instant::now();
    drop(l);
    let map = cache().lock().unwrap().clone();
    let _ = std::fs::create_dir_all(dir());
    if let Ok(s) = serde_json::to_string(&map) {
        let _ = std::fs::write(cache_path(), s);
    }
}

/// Info TMDB só do cache (sem rede). None = ainda não buscado ou miss.
pub fn cached(m: &Movie) -> Option<TmdbInfo> {
    cache().lock().unwrap().get(&key(m)).cloned()
}

/// Pôster do TMDB já verificado no cache.
/// `None` = info ainda não buscada (ou cache antigo sem pôster);
/// `Some(None)` = já buscou e o TMDB não tem pôster;
/// `Some(Some(url))` = URL w500 pronta.
pub fn cached_poster_url(m: &Movie) -> Option<Option<String>> {
    let map = cache().lock().unwrap();
    let info = map.get(&key(m))?;
    if !info.poster_checked {
        return None;
    }
    Some(
        info.poster_path
            .as_deref()
            .and_then(crate::poster::tmdb_url),
    )
}

/// Busca na API (respeita misses da sessão) e grava no cache.
/// Chamadas devem ser limitadas pelo caller (rate limit).
pub fn fetch_and_cache(m: &Movie) -> Option<TmdbInfo> {
    let k = key(m);
    if let Some(info) = cache().lock().unwrap().get(&k).cloned() {
        if info.poster_checked {
            return Some(info);
        }
    }
    if misses().lock().unwrap().contains(&k) {
        return None;
    }
    std::thread::sleep(Duration::from_millis(120)); // ~8 req/s, seguro pro TMDB
    match fetch(m) {
        Some(info) => {
            cache().lock().unwrap().insert(k, info.clone());
            save_throttled();
            Some(info)
        }
        None => {
            misses().lock().unwrap().insert(k);
            None
        }
    }
}

// ==================== busca sob demanda de pôster ====================
//
// Só é acionada quando o pôster do site está ausente ou falhou ao
// baixar. Um worker único processa a fila em ritmo seguro pro TMDB
// (o próprio fetch_and_cache já dorme 120ms) e pede repaint da UI
// quando termina; o resolver lê o resultado do cache no frame seguinte.

type PosterJob = (Movie, egui::Context);

static POSTER_TX: OnceLock<std::sync::mpsc::Sender<PosterJob>> = OnceLock::new();
static POSTER_PENDING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn poster_pending() -> &'static Mutex<HashSet<String>> {
    POSTER_PENDING.get_or_init(|| Mutex::new(HashSet::new()))
}

fn poster_tx() -> &'static std::sync::mpsc::Sender<PosterJob> {
    POSTER_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<PosterJob>();
        std::thread::spawn(move || {
            while let Ok((m, ctx)) = rx.recv() {
                let k = key(&m);
                let _ = fetch_and_cache(&m);
                poster_pending().lock().unwrap().remove(&k);
                ctx.request_repaint();
            }
        });
        tx
    })
}

/// Enfileira (se ainda não estiver no cache/em andamento) a busca dos
/// dados TMDB do título para obter `poster_path`. Barato e idempotente:
/// pode ser chamado a cada frame pelo resolver de pôsteres.
pub fn ensure_poster_async(m: &Movie, ctx: &egui::Context) {
    let k = key(m);
    {
        let map = cache().lock().unwrap();
        if let Some(info) = map.get(&k) {
            if info.poster_checked {
                return;
            }
        }
    }
    if misses().lock().unwrap().contains(&k) {
        return;
    }
    if !poster_pending().lock().unwrap().insert(k.clone()) {
        return;
    }
    if poster_tx().send((m.clone(), ctx.clone())).is_err() {
        poster_pending().lock().unwrap().remove(&k);
    }
}

/// Versão "haystack" normalizada: gêneros oficiais + keywords,
/// pronta pra `contains` contra as regras de sub-gênero.
pub fn haystack(info: &TmdbInfo) -> String {
    let mut h = String::new();
    for g in &info.genres {
        h.push(' ');
        h.push_str(&norm(g).replace('-', " "));
    }
    for k in &info.keywords {
        h.push(' ');
        h.push_str(&norm(&k.replace('-', " ").replace('_', " ")));
    }
    h
}

// ==================== elenco (credits) ====================

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct CastMember {
    pub name: String,
    #[serde(default)]
    pub character: String,
    /// caminho relativo do TMDB ("/abc.jpg") — None = sem foto
    #[serde(default)]
    pub profile_path: Option<String>,
    #[serde(default)]
    pub order: u32,
}

fn cast_cache_path() -> PathBuf {
    dir().join("tmdb_cast_cache.json")
}

fn cast_cache() -> &'static Mutex<HashMap<String, Vec<CastMember>>> {
    static C: OnceLock<Mutex<HashMap<String, Vec<CastMember>>>> = OnceLock::new();
    C.get_or_init(|| {
        let p = cast_cache_path();
        let map = std::fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Mutex::new(map)
    })
}

/// Resolve o id do TMDB (filme ou série) — imdb_id primeiro, senão
/// busca por título+ano. Retorna (id, é_série).
fn resolve_id(m: &Movie) -> Option<(u64, bool)> {
    if let Some(id) = imdb_id(m) {
        let v = get(&format!(
            "/find/{id}?external_source=imdb_id&language=pt-BR"
        ))?;
        let pick = |ptr: &str| v.pointer(ptr).and_then(|x| x.as_u64());
        if m.is_series {
            if let Some(t) = pick("/tv_results/0/id") {
                return Some((t, true));
            }
        }
        if let Some(f) = pick("/movie_results/0/id") {
            return Some((f, false));
        }
        if let Some(t) = pick("/tv_results/0/id") {
            return Some((t, true));
        }
        return None;
    }
    if m.is_series {
        let mut q = format!(
            "/search/tv?query={}&language=pt-BR",
            urlenc(&m.title)
        );
        if let Some(y) = m.year {
            q.push_str(&format!("&first_air_date_year={y}"));
        }
        let v = get(&q)?;
        return v
            .pointer("/results/0/id")
            .and_then(|x| x.as_u64())
            .map(|id| (id, true));
    }
    let mut q = format!(
        "/search/movie?query={}&language=pt-BR&include_adult=false",
        urlenc(&m.title)
    );
    if let Some(y) = m.year {
        q.push_str(&format!("&year={y}"));
    }
    let v = get(&q)?;
    v.pointer("/results/0/id")
        .and_then(|x| x.as_u64())
        .map(|id| (id, false))
}

fn cast_save() {
    let map = cast_cache().lock().unwrap().clone();
    let _ = std::fs::create_dir_all(dir());
    if let Ok(s) = serde_json::to_string(&map) {
        let _ = std::fs::write(cast_cache_path(), s);
    }
}

/// Elenco só do cache (sem rede). None = ainda não buscado.
pub fn cast_cached(m: &Movie) -> Option<Vec<CastMember>> {
    cast_cache().lock().unwrap().get(&key(m)).cloned()
}

/// Busca o elenco na API (top 12 por ordem de crédito) e grava no
/// cache. Rodar em thread — bloqueia ~1-2 requests.
pub fn fetch_cast(m: &Movie) -> Option<Vec<CastMember>> {
    let k = key(m);
    std::thread::sleep(Duration::from_millis(120));
    let (tid, is_tv) = resolve_id(m)?;
    let ep = if is_tv { "tv" } else { "movie" };
    let v = get(&format!("/{ep}/{tid}/credits?language=pt-BR"))?;
    let arr = v.get("cast").and_then(|c| c.as_array())?;
    let mut cast: Vec<CastMember> = arr
        .iter()
        .take(12)
        .filter_map(|c| {
            let name = c.get("name").and_then(|n| n.as_str())?.to_string();
            Some(CastMember {
                name,
                character: c
                    .get("character")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string(),
                profile_path: c
                    .get("profile_path")
                    .and_then(|p| p.as_str())
                    .map(|s| s.to_string()),
                order: c.get("order").and_then(|o| o.as_u64()).unwrap_or(0) as u32,
            })
        })
        .collect();
    cast.sort_by_key(|c| c.order);
    cast_cache().lock().unwrap().insert(k, cast.clone());
    cast_save();
    Some(cast)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie(title: &str, year: Option<u16>) -> Movie {
        Movie {
            id: 1,
            title: title.to_string(),
            title_orig: None,
            year,
            imdb: None,
            imdb_url: None,
            genres: vec![],
            qualities: vec![],
            quality_raw: String::new(),
            audio: crate::model::AudioType::Desconhecido,
            official_dub: false,
            format: None,
            language: None,
            subtitle: None,
            size: None,
            duration: None,
            audio_quality: None,
            video_quality: None,
            server: None,
            synopsis: None,
            poster: None,
            link: String::new(),
            magnet: None,
            magnets: vec![],
            sections: vec![],
            watch_online: None,
            date: String::new(),
            is_series: false,
        }
    }

    #[test]
    fn picks_result_by_title_and_year() {
        let arr = vec![
            serde_json::json!({"id": 1, "title": "Colheita Maldita 3", "release_date": "1995-01-01", "popularity": 5.0}),
            serde_json::json!({"id": 2, "title": "A Colheita Maldita", "release_date": "2009-05-01", "popularity": 2.0}),
        ];
        let m = movie("A Colheita Maldita", Some(2009));
        let pick = pick_result(&arr, &m).unwrap();
        assert_eq!(pick["id"], 2);
    }

    #[test]
    fn parses_poster_and_tv_keywords() {
        let v = serde_json::json!({
            "genres": [{"name": "Drama"}],
            "keywords": {"results": [{"name": "based on novel"}]},
            "poster_path": "/abc.jpg"
        });
        let info = parse_details(&v, true);
        assert!(info.poster_checked);
        assert_eq!(info.poster_path.as_deref(), Some("/abc.jpg"));
        assert_eq!(info.genres, vec!["Drama"]);
        assert_eq!(info.keywords, vec!["based on novel"]);
    }
}
