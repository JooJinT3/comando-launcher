//! Cliente Jikan (API não-oficial do MyAnimeList): enriquece anime com
//! gêneros/themes/demographics oficiais do MAL pra classificação de
//! sub-gêneros. Cache persistente em `ComandoLauncher/mal_cache.json`.

use crate::model::Movie;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const API: &str = "https://api.jikan.moe/v4";

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct MalInfo {
    /// gêneros + themes + demografias + gêneros explícitos (nomes EN do MAL)
    #[serde(default)]
    pub labels: Vec<String>,
    /// só os gêneros oficiais MAL (Action, Comedy...) — usado pra
    /// realocar o título nos buckets de gênero principais
    #[serde(default)]
    pub genres: Vec<String>,
}

fn dir() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    exe.parent()
        .unwrap_or(&exe)
        .join("ComandoLauncher")
}

fn cache_path() -> PathBuf {
    dir().join("mal_cache.json")
}

fn cache() -> &'static Mutex<HashMap<String, MalInfo>> {
    static C: OnceLock<Mutex<HashMap<String, MalInfo>>> = OnceLock::new();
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

/// Chave de cache: título normalizado + ano (MAL não tem imdb id confiável
/// pra anime de catálogo BR; o título costuma bater com o nome romaji/EN).
fn key(m: &Movie) -> String {
    format!(
        "{}|{:?}",
        norm(&m.title).replace(' ', "_"),
        m.year
    )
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

fn names_of(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("name").and_then(|n| n.as_str()))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Busca no Jikan por título (tenta título PT e título original) e
/// extrai genres + themes + demographics + explicit_genres do 1º resultado.
fn fetch(m: &Movie) -> Option<MalInfo> {
    let mut queries: Vec<String> = vec![m.title.clone()];
    if let Some(t) = m.title_orig.as_deref() {
        if !queries.iter().any(|q| norm(q) == norm(t)) {
            queries.push(t.to_string());
        }
    }
    for q in queries {
        let url = format!(
            "{API}/anime?q={}&limit=3&order_by=members&sort=desc",
            urlenc(&q)
        );
        let v: serde_json::Value = client().get(&url).send().ok()?.json().ok()?;
        let data = v.get("data")?.as_array()?;
        // pega o primeiro resultado cujo título normalizado case razoavelmente
        // com a busca (evita anime errado de nome parecido)
        let nq = norm(&q);
        let pick = data.iter().find(|d| {
            let titles = d.get("titles").and_then(|t| t.as_array());
            let main = d.get("title").and_then(|t| t.as_str()).unwrap_or("");
            let mut cand = vec![main.to_string()];
            if let Some(ts) = titles {
                for t in ts {
                    if let Some(n) = t.get("title").and_then(|x| x.as_str()) {
                        cand.push(n.to_string());
                    }
                }
            }
            cand.iter().any(|c| {
                let nc = norm(c);
                nc == nq || nc.contains(&nq) || nq.contains(&nc)
            })
        }).or_else(|| data.first())?;

        let mut info = MalInfo::default();
        info.genres = names_of(pick.get("genres"));
        for key in ["genres", "themes", "demographics", "explicit_genres"] {
            for n in names_of(pick.get(key)) {
                info.labels.push(n);
            }
        }
        if !info.labels.is_empty() {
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

/// Info MAL só do cache (sem rede). None = ainda não buscado ou miss.
pub fn cached(m: &Movie) -> Option<MalInfo> {
    cache().lock().unwrap().get(&key(m)).cloned()
}

/// Busca na API (respeita misses da sessão) e grava no cache.
/// Jikan limita ~3 req/s — sleep de 400ms entre chamadas.
pub fn fetch_and_cache(m: &Movie) -> Option<MalInfo> {
    let k = key(m);
    if misses().lock().unwrap().contains(&k) {
        return None;
    }
    std::thread::sleep(Duration::from_millis(400));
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

/// Versão "haystack" normalizada: labels MAL em minúsculas,
/// pronta pra `contains` contra as regras de sub-gênero de anime.
pub fn haystack(info: &MalInfo) -> String {
    let mut h = String::new();
    for l in &info.labels {
        h.push(' ');
        h.push_str(&norm(&l.replace('-', " ").replace('_', " ")));
    }
    h
}
