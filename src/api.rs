use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::model::{AudioType, MagnetLink, Movie, PostItem, PostLink, PostSection};

const BASE: &str = "https://comando1.com/wp-json/wp/v2";
const UA: &str = "ComandoLauncher/0.1 (rust; eframe)";

#[derive(Clone)]
pub struct Api {
    client: reqwest::blocking::Client,
    /// fallback com IP fixo caso o DNS local falhe (comando1.com fica na Cloudflare)
    pinned: reqwest::blocking::Client,
}

#[derive(Debug, Clone, Default)]
pub struct PostQuery {
    /// ids de categoria (OR no servidor) — usado só quando beneficial
    pub categories: Vec<u64>,
    pub categories_exclude: Vec<u64>,
    pub search: String,
    pub page: u32,
}

impl Api {
    pub fn new() -> Result<Self> {
        let mk = |pin: bool| {
            let mut b = reqwest::blocking::Client::builder()
                .user_agent(UA)
                .timeout(Duration::from_secs(30));
            if pin {
                // IPs atuais da Cloudflare p/ comando1.com
                for ip in ["104.21.76.220", "172.67.201.121"] {
                    b = b.resolve_to_addrs(
                        "comando1.com",
                        &[format!("{ip}:443").parse().unwrap()],
                    );
                }
            }
            b.build().context("falha ao criar http client")
        };
        Ok(Self {
            client: mk(false)?,
            pinned: mk(true)?,
        })
    }

    /// GET com fallback: tenta DNS normal, depois IP fixo (Cloudflare).
    /// Tenta o segundo client tanto em erro de rede quanto em status HTTP de erro.
    fn send(&self, path: &str, query: &[(&str, String)]) -> Result<reqwest::blocking::Response> {
        let url = format!("{BASE}{path}");
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..2 {
            let client = if attempt == 0 { &self.client } else { &self.pinned };
            match client.get(&url).query(query).send() {
                Ok(resp) if resp.status().is_success() => return Ok(resp),
                Ok(resp) => {
                    last_err = Some(anyhow::anyhow!("HTTP {} em {url}", resp.status()));
                }
                Err(e) => last_err = Some(e.into()),
            }
        }
        Err(last_err.unwrap()).context("falha de rede")
    }

    fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let resp = self.send(path, query)?;
        resp.json::<Value>().context("JSON inválido")
    }

    /// Resolve o id da categoria-ano (slug == ano). Cache em memória.
    /// Busca uma página de posts já convertidos em Movie.
    pub fn fetch_page(&self, q: &PostQuery) -> Result<Vec<Movie>> {
        let fields = "id,link,title,date,categories,content";
        let mut query: Vec<(&str, String)> = vec![
            ("per_page", "100".into()), // WordPress REST API limite padrão
            ("page", q.page.to_string()),
            ("orderby", "date".into()),
            ("order", "desc".into()),
            ("_fields", fields.into()),
        ];
        if !q.categories.is_empty() {
            query.push((
                "categories",
                q.categories.iter().map(u64::to_string).collect::<Vec<_>>().join(","),
            ));
        }
        if !q.categories_exclude.is_empty() {
            query.push((
                "categories_exclude",
                q.categories_exclude
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
        if !q.search.is_empty() {
            query.push(("search", q.search.clone()));
        }
        let v = self.get("/posts", &query)?;
        let arr = v.as_array().context("posts não é array")?;
        // catch_unwind: um post que quebre o parser não derruba a página inteira
        Ok(arr
            .iter()
            .filter_map(|v| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_post(v)))
                    .ok()
                    .flatten()
            })
            .collect())
    }

    /// Total de páginas estimado via header X-WP-Total (query leve per_page=1).
    pub fn total_pages(&self, q: &PostQuery) -> Result<u32> {
        let mut query: Vec<(&str, String)> = vec![("per_page", "1".into())];
        if !q.categories.is_empty() {
            query.push((
                "categories",
                q.categories.iter().map(u64::to_string).collect::<Vec<_>>().join(","),
            ));
        }
        if !q.categories_exclude.is_empty() {
            query.push((
                "categories_exclude",
                q.categories_exclude
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
        if !q.search.is_empty() {
            query.push(("search", q.search.clone()));
        }
        // reqwest blocking expõe headers; refaz a request mínima (com fallback de IP)
        let resp = self.send("/posts", &query)?;
        let total: u32 = resp
            .headers()
            .get("x-wp-total")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
            .context("header X-WP-Total ausente")?;
        Ok(total.div_ceil(100).max(1))
    }
}

// ---------------- parsing ----------------

/// busca `needle` sem diferenciar maiúsculas/minúsculas (apenas ASCII),
/// retornando o índice em BYTES na string original. Seguro para UTF-8:
/// bytes ASCII nunca aparecem no meio de um caractere multi-byte.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    if n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// acha `<tag` (case-insensitive) garantindo que o nome da tag termina ali
/// (`<p>`/`<p ` ok; `<pre>`/`<path>` não casam com `<p`)
fn find_tag_ci(html: &str, from: usize, tag: &str) -> Option<usize> {
    let mut search = from;
    while search < html.len() {
        let rel = find_ci(&html[search..], tag)?;
        let abs = search + rel;
        let next = html.as_bytes().get(abs + tag.len()).copied();
        if matches!(
            next,
            Some(b'>') | Some(b' ') | Some(b'\n') | Some(b'\t') | Some(b'\r') | Some(b'/') | None
        ) {
            return Some(abs);
        }
        search = abs + tag.len();
    }
    None
}

/// valor de um atributo dentro de uma tag de abertura (`<a href="...">`),
/// tolerante a aspas simples/duplas, sem aspas, espaços e maiúsculas.
/// Retorna `(valor, offset_do_valor_dentro_da_tag)`.
fn attr_value_at(tag: &str, name: &str) -> Option<(String, usize)> {
    let bytes = tag.as_bytes();
    let mut i = 0usize;
    // pula '<' + nome da tag
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len()
            && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/')
        {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'>' | b'/')
        {
            i += 1;
        }
        let attr_name = &tag[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            let q = bytes[i];
            let (val_start, val_end);
            if q == b'"' || q == b'\'' {
                val_start = i + 1;
                let mut j = val_start;
                while j < bytes.len() && bytes[j] != q {
                    j += 1;
                }
                val_end = j;
                i = if j < bytes.len() { j + 1 } else { j };
            } else {
                val_start = i;
                let mut j = i;
                while j < bytes.len()
                    && !bytes[j].is_ascii_whitespace()
                    && bytes[j] != b'>'
                {
                    j += 1;
                }
                val_end = j;
                i = j;
            }
            if attr_name.eq_ignore_ascii_case(name) {
                return Some((tag[val_start..val_end].to_string(), val_start));
            }
        }
    }
    None
}

/// âncora `<a ...>texto</a>` encontrada no HTML.
struct AnchorHit {
    /// valor bruto do atributo href (entidades ainda codificadas)
    href: String,
    /// posição absoluta do início do valor do href no HTML original
    href_pos: usize,
    /// posição absoluta do início/fim do texto interno da âncora
    inner_start: usize,
    inner_end: usize,
}

/// varre todas as âncoras `<a ...>...</a>` do HTML tolerando tags/atributos
/// em maiúsculas, aspas simples/duplas e href sem aspas.
fn scan_anchors(html: &str) -> Vec<AnchorHit> {
    let mut out = Vec::new();
    let bytes = html.as_bytes();
    let mut pos = 0usize;
    while let Some(tag_start) = find_tag_ci(html, pos, "<a") {
        // fim da tag de abertura, pulando atributos e respeitando aspas
        // apenas no valor (um `"` solto no fim de href sem aspas não pode
        // engolir o resto do documento até a próxima âncora)
        let mut j = tag_start + 2;
        while j < bytes.len() && bytes[j] != b'>' {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() || bytes[j] == b'>' {
                break;
            }
            // nome do atributo
            while j < bytes.len()
                && !bytes[j].is_ascii_whitespace()
                && !matches!(bytes[j], b'=' | b'>' | b'/')
            {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= bytes.len() {
                    break;
                }
                if bytes[j] == b'"' || bytes[j] == b'\'' {
                    let q = bytes[j];
                    j += 1;
                    while j < bytes.len() && bytes[j] != q {
                        j += 1;
                    }
                    if j < bytes.len() {
                        j += 1;
                    }
                } else {
                    while j < bytes.len()
                        && !bytes[j].is_ascii_whitespace()
                        && bytes[j] != b'>'
                    {
                        j += 1;
                    }
                }
            } else if j < bytes.len() && bytes[j] == b'/' {
                j += 1;
            }
        }
        if j >= bytes.len() {
            break;
        }
        let gt = j;
        let open_tag = &html[tag_start..=gt];
        if let Some((href, val_off)) = attr_value_at(open_tag, "href") {
            let href_pos = tag_start + val_off;
            let inner_start = gt + 1;
            let inner_end = find_ci(&html[inner_start..], "</a>")
                .map(|e| inner_start + e)
                .unwrap_or(html.len());
            out.push(AnchorHit {
                href,
                href_pos,
                inner_start,
                inner_end,
            });
        }
        pos = gt + 1;
    }
    out
}

/// posições de início de URLs `magnet:` dentro de um valor de href. Um
/// mesmo href pode conter dois magnets colados separados só por espaço
/// (posts antigos com âncora quebrada) — cada um vira um magnet próprio.
fn magnet_starts(s: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = find_ci(&s[from..], "magnet:") {
        let at = from + rel;
        let sep_ok = at == 0 || s.as_bytes()[at - 1].is_ascii_whitespace();
        if sep_ok {
            starts.push(at);
        }
        from = at + 7;
    }
    starts
}

/// decodifica entidades HTML (nomeadas comuns + numéricas decimais/hex),
/// repetindo para pegar `&amp;amp;`/`&amp;#038;` duplamente escapados.
/// O WordPress do site entrega `&#038;` no meio dos magnets — sem
/// decodificar, `dn`/`tr` eram perdidos pelo parser do magnet.
pub(crate) fn html_decode(s: &str) -> String {
    fn decode_named(name: &str) -> Option<&'static str> {
        Some(match name {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" => "'",
            "nbsp" => " ",
            "ndash" => "–",
            "mdash" => "—",
            "hellip" => "…",
            "lsquo" => "‘",
            "rsquo" => "’",
            "ldquo" => "“",
            "rdquo" => "”",
            "laquo" => "«",
            "raquo" => "»",
            "ordf" => "ª",
            "ordm" => "º",
            "deg" => "°",
            "copy" => "©",
            "reg" => "®",
            "trade" => "™",
            "middot" => "·",
            "bull" => "•",
            _ => return None,
        })
    }
    fn decode_entity(ent: &str) -> Option<String> {
        if let Some(num) = ent.strip_prefix('#') {
            let (radix, digits) = match num.strip_prefix(['x', 'X']) {
                Some(hex) => (16, hex),
                None => (10, num),
            };
            if digits.is_empty() {
                return None;
            }
            let n = u32::from_str_radix(digits, radix).ok()?;
            if matches!(n, 0x09 | 0x0a | 0x0d) {
                return Some(" ".to_string());
            }
            if n < 0x20 || n == 0x7f {
                // controles (ex.: &#0;) não devem virar lixo no texto/URL
                return Some(String::new());
            }
            return Some(char::from_u32(n)?.to_string());
        }
        let lower = ent.to_ascii_lowercase();
        let accented = match lower.as_str() {
            "aacute" => 'á',
            "agrave" => 'à',
            "acirc" => 'â',
            "atilde" => 'ã',
            "auml" => 'ä',
            "eacute" => 'é',
            "egrave" => 'è',
            "ecirc" => 'ê',
            "euml" => 'ë',
            "iacute" => 'í',
            "igrave" => 'ì',
            "icirc" => 'î',
            "iuml" => 'ï',
            "oacute" => 'ó',
            "ograve" => 'ò',
            "ocirc" => 'ô',
            "otilde" => 'õ',
            "ouml" => 'ö',
            "uacute" => 'ú',
            "ugrave" => 'ù',
            "ucirc" => 'û',
            "uuml" => 'ü',
            "ccedil" => 'ç',
            "ntilde" => 'ñ',
            _ => '\0',
        };
        if accented != '\0' {
            let mut ch = accented;
            if ent
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_uppercase())
            {
                if let Some(up) = ch.to_uppercase().next() {
                    ch = up;
                }
            }
            return Some(ch.to_string());
        }
        decode_named(&lower).map(str::to_string)
    }

    let mut cur = s.to_string();
    for _ in 0..5 {
        if !cur.contains('&') {
            break;
        }
        let mut out = String::with_capacity(cur.len());
        let mut changed = false;
        let mut i = 0usize;
        while i < cur.len() {
            let rest = &cur[i..];
            if let Some(after_amp) = rest.strip_prefix('&') {
                if let Some(semi) = after_amp.find(';').filter(|&p| p <= 12) {
                    let ent = &after_amp[..semi];
                    if !ent.is_empty() && !ent.contains('&') {
                        if let Some(decoded) = decode_entity(ent) {
                            out.push_str(&decoded);
                            i += 1 + semi + 1;
                            changed = true;
                            continue;
                        }
                    }
                }
            }
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        cur = out;
        if !changed {
            break;
        }
    }
    cur
}

/// limpa uma URL extraída do HTML: decodifica entidades, remove caracteres
/// de controle (posts antigos têm `\x00` no meio do hash/tracker), tira
/// aspas/espaços residuais e normaliza o esquema `magnet:` para minúsculo.
fn clean_url(raw: &str) -> String {
    let decoded: String = html_decode(raw)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let mut u = decoded
        .trim_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'')
        .to_string();
    if u.len() >= 7 && u.as_bytes()[..7].eq_ignore_ascii_case(b"magnet:") {
        u.replace_range(..7, "magnet:");
    }
    u
}

/// remove tags; <br> e </p> viram quebra de linha
fn strip_html(html: &str) -> String {
    let mut s = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut chars = html.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            // olha à frente para <br, </p, </div → newline
            let ahead: String = chars.clone().take(5).collect::<String>().to_lowercase();
            if ahead.starts_with("br") || ahead.starts_with("/p") || ahead.starts_with("/div") {
                s.push('\n');
            }
            in_tag = true;
            continue;
        }
        if c == '>' {
            in_tag = false;
            continue;
        }
        if !in_tag {
            s.push(c);
        }
    }
    html_decode(&s)
}

/// ajusta índice para o fim do char mais próximo (>= i)
fn ceil_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn field<'a>(lines: &'a [&'a str], label: &str) -> Option<&'a str> {
    let prefix = format!("{}:", label);
    lines.iter().find_map(|l| {
        let t = l.trim();
        if t.to_lowercase().starts_with(&prefix.to_lowercase()) {
            // prefix.len() pode cair dentro de char multi-byte — ajusta
            let i = ceil_boundary(t, prefix.len().min(t.len()));
            Some(t[i..].trim())
        } else {
            None
        }
    })
}

fn parse_float_br(s: &str) -> Option<f32> {
    // aceita "6.1", "7,7/10", "8.0"
    let cleaned: String = s
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .collect();
    let cleaned = cleaned.replace(',', ".");
    cleaned.parse().ok()
}

fn parse_year(s: &str) -> Option<u16> {
    for (i, w) in s.split(|c: char| !c.is_ascii_digit()).enumerate() {
        let _ = i;
        if w.len() == 4 {
            if let Ok(y) = w.parse::<u16>() {
                if (1900..=2100).contains(&y) {
                    return Some(y);
                }
            }
        }
    }
    None
}

/// extrai tokens de qualidade de um texto (campo Qualidade + slug do post)
fn parse_qualities(text: &str) -> Vec<String> {
    let low = text.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    let push = |q: &str, out: &mut Vec<String>| {
        if !out.iter().any(|x| x == q) {
            out.push(q.to_string());
        }
    };
    if low.contains("2160") || low.contains("4k") {
        push("4K", &mut out);
    }
    if low.contains("1080") {
        push("1080p", &mut out);
    }
    if low.contains("720") {
        push("720p", &mut out);
    }
    if low.contains("480") {
        push("480p", &mut out);
    }
    // fonte
    for (token, label) in [
        ("camrip", "CAMRip"),
        ("hdts", "HDTS"),
        ("hdtv", "HDTV"),
        ("web-dl", "WEB-DL"),
        ("webdl", "WEB-DL"),
        ("webrip", "WEBRip"),
        ("bluray", "BluRay"),
        ("blu-ray", "BluRay"),
        ("brrip", "BRRip"),
        ("bdrip", "BDRip"),
        ("dvdrip", "DVDRip"),
        ("dvdscr", "DVDScr"),
        ("hdcam", "HDCAM"),
        ("3d", "3D"),
    ] {
        if low.contains(token) {
            push(label, &mut out);
        }
    }
    out
}

fn infer_audio(title_slug: &str, idioma: Option<&str>, legenda: Option<&str>) -> AudioType {
    let t = title_slug.to_lowercase();
    let lang = idioma.unwrap_or("").to_lowercase();
    let leg = legenda.unwrap_or("").to_lowercase();
    let has_pt = lang.contains("portugu") || t.contains("dublado");
    let has_en = lang.contains("ingl") || lang.contains("english") || t.contains("dual");
    if t.contains("dual") || (has_pt && has_en) {
        AudioType::Dual
    } else if leg.contains("s/l") || leg.contains("sem legenda") {
        // S/L geralmente = sem legenda, mas se só PT → dublado
        if has_pt {
            AudioType::Dublado
        } else {
            AudioType::Legendado
        }
    } else if t.contains("legendado") {
        AudioType::Legendado
    } else if has_pt {
        AudioType::Dublado
    } else if !lang.is_empty() {
        AudioType::Legendado
    } else {
        AudioType::Desconhecido
    }
}

fn extract_href_near(html: &str, needle: &str) -> Option<String> {
    // procura o link cujo texto da âncora contém `needle`
    let anchors = scan_anchors(html);
    for hit in &anchors {
        let text = strip_html(&html[hit.inner_start..hit.inner_end]);
        if find_ci(&text, needle).is_some() {
            let url = clean_url(&hit.href);
            if url.starts_with("http") {
                return Some(url);
            }
        }
    }
    // fallback: último href que aparece até 400 chars antes do texto
    let abs = find_ci(html, needle)?;
    let mut best: Option<&AnchorHit> = None;
    for hit in &anchors {
        if hit.href_pos < abs && abs - hit.href_pos <= 400 {
            best = Some(hit);
        }
    }
    let url = clean_url(&best?.href);
    if url.starts_with("http") {
        Some(url)
    } else {
        None
    }
}

/// fim da tag `>` respeitando aspas (alt pode conter `>`)
fn tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote = 0u8;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
    }
    None
}

/// melhor URL de um `srcset` (maior descritor `w`/`x`)
fn best_srcset_url(raw: &str) -> Option<(String, i32)> {
    let mut best: Option<(u32, String)> = None;
    for part in raw.split(',') {
        let mut it = part.split_whitespace();
        let Some(url) = it.next() else { continue };
        let Some(url) = crate::poster::normalize(&html_decode(url)) else {
            continue;
        };
        let mut weight = 1u32;
        if let Some(desc) = it.next() {
            if let Some(w) = desc.strip_suffix('w').and_then(|n| n.parse::<u32>().ok()) {
                weight = w;
            } else if let Some(x) = desc.strip_suffix('x').and_then(|n| n.parse::<f32>().ok()) {
                weight = (x * 300.0) as u32;
            }
        }
        if best.as_ref().is_none_or(|(bw, _)| weight > *bw) {
            best = Some((weight, url));
        }
    }
    best.map(|(w, u)| (u, 10 + (w.min(1600) as i32 / 200)))
}

fn poster_score(url: &str, alt: &str, w: Option<u32>, h: Option<u32>) -> i32 {
    let low = url.to_ascii_lowercase();
    let path_low = low.split('?').next().unwrap_or(&low);
    if let (Some(w), Some(h)) = (w, h) {
        if w < 70 || h < 70 {
            return -10000;
        }
    }
    let junk = [
        "favicon",
        "site-logo",
        "logo-site",
        "logo-",
        "-logo",
        "logo.",
        "/logo",
        "gravatar",
        "sprite",
        "emoji",
        "smilies",
        "placeholder",
        "blank.gif",
        "spacer",
        "pixel.gif",
        "transparent.png",
        "loading.gif",
        "no-image",
        "noimage",
        "default-avatar",
        "avatar-default",
        "logo-2-",
    ];
    if junk.iter().any(|j| path_low.contains(j)) {
        return -1000;
    }
    let mut score = 0;
    let has_ext = [".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".avif"]
        .iter()
        .any(|e| path_low.ends_with(e));
    if has_ext {
        score += 25;
    }
    if low.contains("image.tmdb.org") {
        score += 90;
    } else if low.contains("/wp-content/uploads/") {
        score += 25;
    } else if [
        "imgur.com",
        "blogger.googleusercontent.com",
        "bp.blogspot.com",
        "media-amazon.com",
        "imagem.app",
        "ibb.co",
        "fstatic.com",
        "nflximg.net",
        "gstatic.com",
        "yandex.net",
        "googleusercontent.com",
    ]
    .iter()
    .any(|h| low.contains(h))
    {
        score += 20;
    }
    if low.contains("poster") || low.contains("capa") || low.contains("cover") {
        score += 10;
    }
    if alt.contains("poster") || alt.contains("capa") || alt.contains("cover") {
        score += 15;
    }
    if !has_ext && score < 20 {
        score -= 20;
    }
    if let (Some(w), Some(h)) = (w, h) {
        score += (w.min(h).min(500) / 25) as i32;
    }
    score
}

/// Extrai a melhor imagem candidata a capa do HTML do post: varre todos
/// os `<img>`, entende lazy-load (`data-src`, `data-lazy-src`, `srcset`),
/// descarta ícones/logos/placeholders e prefere uploads/TMDB.
fn extract_poster_from_html(html: &str) -> Option<String> {
    let mut best: Option<(i32, String)> = None;
    let mut pos = 0usize;
    while let Some(start) = find_tag_ci(html, pos, "<img") {
        let Some(end) = tag_end(html, start) else { break };
        let tag = &html[start..=end];
        pos = end + 1;
        let w = attr_value_at(tag, "width")
            .and_then(|(v, _)| v.trim().parse::<u32>().ok());
        let h = attr_value_at(tag, "height")
            .and_then(|(v, _)| v.trim().parse::<u32>().ok());
        let alt = attr_value_at(tag, "alt")
            .map(|(v, _)| html_decode(&v).to_lowercase())
            .unwrap_or_default();
        let mut cands: Vec<(String, i32)> = Vec::new();
        for name in [
            "data-src",
            "data-lazy-src",
            "data-original",
            "data-lazy",
            "src",
        ] {
            if let Some((v, _)) = attr_value_at(tag, name) {
                if let Some(u) = crate::poster::normalize(&html_decode(&v)) {
                    let bonus = if name == "src" { 0 } else { 8 };
                    cands.push((u, bonus));
                }
            }
        }
        for name in ["data-srcset", "srcset"] {
            if let Some((v, _)) = attr_value_at(tag, name) {
                if let Some(u) = best_srcset_url(&v) {
                    cands.push(u);
                }
            }
        }
        for (u, bonus) in cands {
            let score = bonus + poster_score(&u, &alt, w, h);
            if score > 0 && best.as_ref().is_none_or(|(bs, _)| score > *bs) {
                best = Some((score, u));
            }
        }
    }
    best.map(|(_, u)| u)
}

/// Imagem destacada quando o post vem com `_embed=wp:featuredmedia`.
fn embedded_featured_image(v: &Value) -> Option<String> {
    let m = v
        .pointer("/_embedded/wp:featuredmedia/0")
        .or_else(|| v.pointer("/_embedded/wp:featuredmedia"))?;
    let m = if m.is_array() { m.get(0)? } else { m };
    let raw = m
        .get("source_url")
        .and_then(|x| x.as_str())
        .or_else(|| m.pointer("/media_details/sizes/full/source_url").and_then(|x| x.as_str()))
        .or_else(|| m.pointer("/media_details/sizes/large/source_url").and_then(|x| x.as_str()))
        .or_else(|| m.pointer("/media_details/sizes/medium_large/source_url").and_then(|x| x.as_str()))?;
    let u = crate::poster::normalize(raw)?;
    // se o featured media for um banner/logo óbvio, ignora
    let low = u.to_ascii_lowercase();
    if ["favicon", "site-logo", "logo-site", "placeholder", "no-image"]
        .iter()
        .any(|j| low.contains(j))
    {
        return None;
    }
    Some(u)
}

fn clean_title(raw: &str) -> String {
    // remove sufixos tipo " Torrent (2026) Dublado 1080p"
    let mut t = raw.trim().to_string();
    for pat in [" Torrent", " torrent", " – Torrent", " - Torrent"] {
        if let Some(i) = t.find(pat) {
            t.truncate(i);
        }
    }
    // corta no primeiro " (" seguido de ano
    if let Some(i) = t.find(" (") {
        let tail = &t[i..];
        if parse_year(tail).is_some() {
            t.truncate(i);
        }
    }
    t.trim().to_string()
}

/// Extrai "Episódio NN" do texto anterior ao magnet — posts de série
/// marcam cada episódio de várias formas: "Episódio 01:", "Episode 3",
/// "Ep. 12", "S01E05", "1x05", "cap. 3", e ranges "01 ao 07".
fn episode_label(back_text: &str) -> Option<String> {
    use std::sync::OnceLock;
    // padrões (case-insensitive):
    //  g1,g2 = "episódio/ep/cap N [ao/até/e M]"  → Episódio N [ao M]
    //  g3,g4 = "S01E05"                          → Episódio 05
    //  g5,g6 = "1x05"                            → Episódio 05
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:epis[a-zà-ú]*|ep\.?|cap[ií]tulo|cap\.?)\s*[:#\-–]?\s*(\d{1,3})(?:\s*(?:ao|até|a|e|\-|–)\s*(\d{1,3}))?|\bs(\d{1,2})e(\d{1,3})\b|\b(\d{1,2})x(\d{1,3})\b",
        )
        .unwrap()
    });
    // janela generosa: o marcador do episódio fica logo antes dos links,
    // mas posts com formatação pesada podem afastar uns ~1KB
    let tail = &back_text[back_text.len().saturating_sub(1500)..];
    // último match = o mais próximo do magnet
    let caps = re.captures_iter(tail).last()?;
    let num = |i: usize| caps.get(i).map(|m| m.as_str().to_string());
    if let Some(n) = num(1) {
        // range "Episódio 01 ao 07" — preserva como no post; o fim
        // precisa ser plausível (> início e perto dele) senão "episódio
        // 1 e 720p" viraria range falso "01 ao 720"
        return Some(match num(2) {
            Some(end) => match (n.parse::<u32>(), end.parse::<u32>()) {
                (Ok(a), Ok(b)) if b > a && b - a <= 50 => {
                    format!("Episódio {n} ao {end}")
                }
                _ => format!("Episódio {n}"),
            },
            None => format!("Episódio {n}"),
        });
    }
    if let Some(n) = num(4).or_else(|| num(6)) {
        return Some(format!("Episódio {n}"));
    }
    None
}

/// extrai TODOS os magnets do post com o texto do link que os antecede
/// (o site oferece "Download Dublado", "Download Legendado" etc. como
/// âncoras separadas — antes só o primeiro era usado e as outras
/// versões ficavam invisíveis)
fn extract_magnets(html: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for hit in scan_anchors(html) {
        let starts = magnet_starts(&hit.href);
        if starts.is_empty() {
            continue;
        }
        // texto da âncora: <a href="magnet:...">720p</a> — nos posts de
        // série o rótulo do link É a qualidade do episódio
        let anchor = strip_html(&html[hit.inner_start..hit.inner_end])
            .trim()
            .to_lowercase();
        for (idx, &at) in starts.iter().enumerate() {
            let end = starts
                .get(idx + 1)
                .copied()
                .unwrap_or(hit.href.len());
            let url = clean_url(&hit.href[at..end]);
            if !url.starts_with("magnet:") || url.len() <= 7 {
                continue;
            }
            let abs = hit.href_pos + at;
            // contexto anterior: ~20000 chars de HTML → texto corrido com
            // os marcadores do post. Precisa ser grande: numa temporada de
            // 10 episódios o header ":: LEGENDADO ::" fica a ~4000+ chars
            // do último magnet — janela curta perdia o áudio das últimas eps.
            let mut win_start = abs.saturating_sub(20000);
            // win_start pode cair no meio de um char UTF-8 multibyte
            // (acentos, emojis) — alinha na fronteira ou o slice panica
            // e mata o worker de fetch inteiro
            while !html.is_char_boundary(win_start) {
                win_start += 1;
            }
            let back_text = strip_html(&html[win_start..abs]).to_lowercase();
            // episódio mais próximo: "Episódio 01" / "Episode 3" / "Ep. 12"
            let ep_label = episode_label(&back_text);
            // áudio: última ocorrência de dublado/legendado/dual no contexto
            // (o header da seção atual é sempre o mais próximo do magnet)
            let audio_label = [
                ("dublado", "Dublado"),
                ("legendado", "Legendado"),
                ("dual", "Dual"),
            ]
            .iter()
            .filter_map(|(k, l)| back_text.rfind(k).map(|p| (p, *l)))
            .max_by_key(|(p, _)| *p)
            .map(|(_, l)| l);
            let mut label_parts: Vec<String> = Vec::new();
            if let Some(ep) = ep_label {
                label_parts.push(ep);
            }
            if let Some(a) = audio_label {
                label_parts.push(a.to_string());
            }
            // qualidade: a âncora tem prioridade ("720p" é o rótulo do link);
            // sem dígito nela, varre os tokens no contexto (posts de filme
            // usam âncora genérica "Download Magnet")
            let qual_src = if anchor.chars().any(|c| c.is_ascii_digit()) {
                anchor.as_str()
            } else {
                back_text.as_str()
            };
            for (tok, lab) in [
                ("2160", "4K"), ("4k", "4K"), ("1080", "1080p"), ("720", "720p"),
                ("480", "480p"), ("camrip", "CAMRip"), ("web-dl", "WEB-DL"),
                ("webrip", "WEBRip"), ("bluray", "BluRay"), ("blu-ray", "BluRay"),
                ("brrip", "BRRip"), ("bdrip", "BDRip"), ("hdtv", "HDTV"),
                ("hdrip", "HDRip"), ("dvdrip", "DVDRip"),
            ] {
                if qual_src.contains(tok) && !label_parts.iter().any(|p| p == lab) {
                    label_parts.push(lab.into());
                }
            }
            // tamanho tipo "(2.94 GB)" — último parêntese do contexto
            // (janela grande: nth(1) pegaria texto não relacionado)
            if let Some(gb) = back_text
                .rfind('(')
                .and_then(|i| {
                    let inner = &back_text[i + 1..];
                    inner.find(')').map(|e| inner[..e].trim().to_string())
                })
                .filter(|s| s.ends_with("gb") || s.ends_with("mb"))
            {
                label_parts.push(gb.to_uppercase());
            }
            let mut label = label_parts.join(" • ");
            if label.is_empty() {
                label = anchor.trim().to_string();
            }
            if seen.insert(url.to_lowercase()) {
                out.push((label, url));
            }
        }
    }
    out
}

/// extrai todos os <a href="...">texto</a> de um bloco — tolerante a
/// aspas simples, HREF maiúsculo, href sem aspas e URLs com entidades.
/// Usa exatamente a mesma limpeza do extract_magnets para as URLs baterem.
fn extract_anchors(block: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for hit in scan_anchors(block) {
        let text = strip_html(&block[hit.inner_start..hit.inner_end])
            .trim()
            .to_string();
        let starts = magnet_starts(&hit.href);
        if !starts.is_empty() {
            for (idx, &at) in starts.iter().enumerate() {
                let end = starts
                    .get(idx + 1)
                    .copied()
                    .unwrap_or(hit.href.len());
                let url = clean_url(&hit.href[at..end]);
                if url.starts_with("magnet:") && url.len() > 7 {
                    out.push((text.clone(), url));
                }
            }
        } else {
            let url = clean_url(&hit.href);
            if url.starts_with("http") {
                out.push((text, url));
            }
        }
    }
    out
}

/// primeiro texto de <b>...</b> ou <strong>...</strong> de um bloco
fn first_bold_text(block: &str) -> String {
    let mut pos = 0usize;
    while pos < block.len() {
        // acha o próximo <b ...> ou <strong ...> (case-insensitive)
        let b_pos = find_tag_ci(block, pos, "<b");
        let s_pos = find_tag_ci(block, pos, "<strong");
        let (abs, is_strong) = match (b_pos, s_pos) {
            (Some(b), Some(s)) if b <= s => (b, false),
            (Some(_), Some(s)) => (s, true),
            (Some(b), None) => (b, false),
            (None, Some(s)) => (s, true),
            (None, None) => break,
        };
        let Some(gt_rel) = block[abs..].find('>') else { break };
        let inner_start = abs + gt_rel + 1;
        let close = if is_strong { "</strong>" } else { "</b>" };
        if let Some(e) = find_ci(&block[inner_start..], close) {
            let inner_end = inner_start + e;
            let t = strip_html(&block[inner_start..inner_end])
                .trim()
                .trim_end_matches(':')
                .trim()
                .to_string();
            if !t.is_empty() {
                return t;
            }
            pos = inner_end + close.len();
        } else {
            break;
        }
    }
    String::new()
}

/// limpa título de seção: ":: LEGENDADO ::" → "LEGENDADO"
fn clean_section_title(s: &str) -> String {
    let t = strip_html(s).trim().to_string();
    t.trim_matches(':')
        .trim()
        .trim_matches(|c: char| c == ':' || c == ' ')
        .trim()
        .to_string()
}

/// Parseia o conteúdo do post em seções de download, replicando a
/// estrutura do site: ":: LEGENDADO ::" → "Episódio 01:" → links.
/// Retorna vazio quando o post não tem essa estrutura (fallback pros
/// magnets soltos).
fn parse_sections(content_html: &str) -> Vec<PostSection> {
    let mut out: Vec<PostSection> = Vec::new();
    let mut cur_title = String::new();
    let mut hr_pending = false;
    let mut i = 0usize;
    let len = content_html.len();
    while i < len {
        // próximo marcador: <h2 (título de seção), <hr (divisor), <p (bloco)
        // — tags em minúsculas/maiúsculas, sempre respeitando limite do nome
        let mut best: Option<(usize, u8)> = None;
        for (tag, code) in [("<h2", 1u8), ("<hr", 2u8), ("<p", 3u8)] {
            if let Some(abs) = find_tag_ci(content_html, i, tag) {
                if best.map_or(true, |(bp, _)| abs < bp) {
                    best = Some((abs, code));
                }
            }
        }
        let Some((pos, code)) = best else { break };
        match code {
            1 => {
                // <h2 ...>...</h2>
                let Some(end) = find_ci(&content_html[pos..], "</h2>") else { break };
                let inner = &content_html[pos..pos + end];
                let inner = &inner[inner.find('>').map(|g| g + 1).unwrap_or(2)..];
                let t = clean_section_title(inner);
                if !t.is_empty() {
                    cur_title = t;
                }
                i = pos + end + 5;
                hr_pending = false;
            }
            2 => {
                // <hr ...>: o título vem do próximo heading/strong
                hr_pending = true;
                i = pos + 3;
            }
            _ => {
                // <p ...>...</p>
                let Some(end) = find_ci(&content_html[pos..], "</p>") else { break };
                let block = &content_html[pos..pos + end];
                i = pos + end + 4;
                // <strong>TÍTULO</strong> logo após <hr> define a seção
                // (posts de filme não usam <h2>)
                if hr_pending {
                    let st = first_bold_text(block);
                    if !st.is_empty() && find_ci(block, "magnet:").is_none() {
                        cur_title = st;
                    }
                    hr_pending = false;
                }
                let anchors = extract_anchors(block);
                let mut links: Vec<PostLink> = Vec::new();
                for (text, url) in anchors {
                    if url.starts_with("magnet:") || url.starts_with("http") {
                        links.push(PostLink { text, url });
                    }
                }
                // item sem magnet não é download (links de categoria,
                // codec pack etc) — fora, senão vira lixo na página
                if !links.iter().any(|l| l.url.starts_with("magnet:")) {
                    continue;
                }
                let label = first_bold_text(block);
                let sec = out
                    .iter_mut()
                    .find(|s| s.title == cur_title);
                let item = PostItem { label, links };
                match sec {
                    Some(s) => s.items.push(item),
                    None => out.push(PostSection {
                        title: cur_title.clone(),
                        items: vec![item],
                    }),
                }
            }
        }
    }
    // seções sem itens úteis não interessam
    out.retain(|s| !s.items.is_empty());
    out
}

fn parse_post(v: &Value) -> Option<Movie> {
    let id = v["id"].as_u64()?;
    let link = v["link"].as_str()?.to_string();
    let slug = link.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_lowercase();
    let date = v["date"].as_str().unwrap_or("").to_string();
    let content_html = v["content"]["rendered"].as_str().unwrap_or("");
    let title_rendered = v["title"]["rendered"].as_str().unwrap_or("");

    let text = strip_html(content_html);
    let lines: Vec<&str> = text.lines().collect();

    let title_pt = field(&lines, "Título Traduzido")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let title_orig = field(&lines, "Título Original")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("N/A"));
    let title = title_pt
        .clone()
        .unwrap_or_else(|| clean_title(&html_decode(title_rendered)));

    let imdb_str = field(&lines, "IMDb");
    let imdb = imdb_str.and_then(parse_float_br);
    let imdb_url = imdb_str.and_then(|_| {
        // imdb link no html bruto
        let pos = content_html.find("imdb.com/title/")?;
        let rest = &content_html[..pos];
        let h = rest.rfind("href=\"")?;
        let r = &content_html[h + 6..];
        let e = r.find('"')?;
        let u = html_decode(&r[..e]);
        if u.starts_with("http") { Some(u) } else { None }
    });

    let year = field(&lines, "Lançamento")
        .and_then(parse_year)
        .or_else(|| parse_year(&slug))
        .or_else(|| parse_year(&title));

    let genres: Vec<String> = field(&lines, "Gênero")
        .map(|g| {
            // gêneros vêm compostos/variações ("drama | suspense",
            // "comedia romantica", "terro", "ação e aventura"). O módulo
            // genre separa compostos, corrige sinônimos/typos e preserva
            // tags temáticas (shounen, ecchi, sobrenatural...) sem criar
            // buckets fantasmas fora de KNOWN_GENRES.
            let mut out: Vec<String> = Vec::new();
            for piece in g.split([',', '|', '/']) {
                for tag in crate::genre::normalize_genre_tags(piece) {
                    if !out.contains(&tag) {
                        out.push(tag);
                    }
                }
            }
            out
        })
        .unwrap_or_default();

    let quality_raw = field(&lines, "Qualidade").unwrap_or("").to_string();
    let mut qualities = parse_qualities(&quality_raw);
    for q in parse_qualities(&slug) {
        if !qualities.contains(&q) {
            qualities.push(q);
        }
    }

    let idioma = field(&lines, "Idioma").map(|s| s.to_string());
    let legenda = field(&lines, "Legenda").map(|s| s.to_string());
    let audio = infer_audio(&slug, idioma.as_deref(), legenda.as_deref());
    let official_dub = {
        let t = format!("{} {}", slug, title.to_lowercase());
        t.contains("dublado oficial") || t.contains("dub oficial")
    };

    // sinopse: texto após "SINOPSE:" até linha em branco ou fim do bloco de info
    let synopsis = {
        let idx = lines.iter().position(|l| l.trim().to_uppercase().starts_with("SINOPSE"));
        idx.and_then(|i| {
            let first = lines[i].split_once(':').map(|x| x.1).unwrap_or("").trim();
            let mut parts: Vec<String> = Vec::new();
            if !first.is_empty() {
                parts.push(first.to_string());
            }
            for l in lines[i + 1..].iter() {
                let t = l.trim();
                if t.is_empty() {
                    break;
                }
                // para quando volta a ser título do post / botões
                if t.contains("Torrent (") || t.starts_with("ASSISTIR") || t.starts_with("Download") {
                    break;
                }
                parts.push(t.to_string());
            }
            let s = parts.join(" ").trim().to_string();
            if s.is_empty() { None } else { Some(s) }
        })
    };

    // magnets: TODOS os links magnet do post (dublado/legendado/dual/
    // qualidades) — `magnet` continua sendo o primeiro p/ compat
    let magnets_raw = extract_magnets(content_html);
    let magnet = magnets_raw.first().map(|(_, u)| u.clone());

    // assistir online: link cujo texto contém "assistir"
    let watch_online = extract_href_near(content_html, "assistir").filter(|u| {
        !u.contains("comando1.com") && !u.contains("#")
    });

    // estrutura do post (seções de áudio → episódios → links) — a página
    // de detalhe replica o post original quando isso existe
    let sections = parse_sections(content_html);

    // capa: imagem destacada (quando embedada) tem prioridade; senão
    // varre o HTML do post (lazy-load, srcset, descarta logos/ícones)
    let poster = embedded_featured_image(v)
        .or_else(|| extract_poster_from_html(content_html));

    let is_series = slug.contains("temporada")
        || slug.contains("minisserie")
        || slug.contains("-serie-")
        || title.to_lowercase().contains("temporada");

    Some(Movie {
        id,
        title,
        title_orig,
        year,
        imdb,
        imdb_url,
        genres,
        qualities,
        quality_raw,
        audio,
        official_dub,
        format: field(&lines, "Formato").map(|s| s.to_string()),
        language: idioma,
        subtitle: legenda,
        size: field(&lines, "Tamanho").map(|s| s.to_string()),
        duration: field(&lines, "Duração").map(|s| s.to_string()),
        audio_quality: field(&lines, "Qualidade do Áudio").map(|s| s.to_string()),
        video_quality: field(&lines, "Qualidade de Vídeo").map(|s| s.to_string()),
        server: field(&lines, "Servidor").map(|s| s.to_string()),
        synopsis,
        poster,
        link,
        magnet,
        magnets: magnets_raw
            .into_iter()
            .map(|(label, magnet)| MagnetLink { label, magnet })
            .collect(),
        sections,
        watch_online,
        date,
        is_series,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(c: char) -> String {
        c.to_string().repeat(40)
    }

    #[test]
    fn html_decode_entities_nested_and_case_insensitive() {
        assert_eq!(
            html_decode("x&#038;y&#x26;z&amp;w&amp;amp;v&QUOT;q&Atilde;o"),
            "x&y&z&w&v\"q\u{c3}o"
        );
        assert_eq!(html_decode("&amp;#038;"), "&");
        assert_eq!(html_decode("&amp;amp;"), "&");
        assert_eq!(html_decode("sem entidade & solto"), "sem entidade & solto");
    }

    #[test]
    fn clean_url_decodes_controls_and_quotes() {
        let raw = "  &#109;agnet:?xt=urn:btih:abc\u{0}def&#038;dn=x&QUOT;  ";
        assert_eq!(clean_url(raw), "magnet:?xt=urn:btih:abcdef&dn=x");
        assert_eq!(
            clean_url("MAGNET:?xt=urn:btih:abc"),
            "magnet:?xt=urn:btih:abc"
        );
    }

    #[test]
    fn extract_magnets_handles_malformed_html() {
        let h1 = hash('a');
        let h2 = hash('b');
        let h3 = hash('c');
        let h4 = hash('d');
        let h5 = hash('e');
        let html = format!(
            r#"
            <A HREF="MAGNET:?xt=urn:btih:{h1}&amp;dn=One">720p</A>
            <a href='magnet:?xt=urn:btih:{h2}&#038;dn=Two'>1080p</a>
            <a href=magnet:?xt=urn:btih:{h3}&quot;>Dual</a>
            <a href="magnet:?xt=urn:btih:{h4}&dn=A magnet:?xt=urn:btih:{h5}&dn=B">Dublado</a>
            <a href="magnet:?xt=urn:btih:{h2}&amp;dn=Two">dup</a>
            <a href=magnet:?xt=urn:btih:{h3}">quoted-lixo</a>
            "#
        );
        let got = extract_magnets(&html);
        let urls: Vec<&str> = got.iter().map(|(_, u)| u.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                format!("magnet:?xt=urn:btih:{h1}&dn=One"),
                format!("magnet:?xt=urn:btih:{h2}&dn=Two"),
                format!("magnet:?xt=urn:btih:{h3}"),
                format!("magnet:?xt=urn:btih:{h4}&dn=A"),
                format!("magnet:?xt=urn:btih:{h5}&dn=B"),
            ]
        );
    }

    #[test]
    fn dedup_ignores_hash_case() {
        let lower = hash('a');
        let upper = hash('A');
        let html = format!(
            r#"<a href="magnet:?xt=urn:btih:{lower}">1</a>
               <a href="magnet:?xt=urn:btih:{upper}">2</a>"#
        );
        assert_eq!(extract_magnets(&html).len(), 1);
    }

    #[test]
    fn sections_and_magnets_use_same_urls() {
        let h1 = hash('a');
        let h2 = hash('b');
        let html = format!(
            r#"<H2>:: DUBLADO ::</H2>
            <P><STRONG>Episódio 01</STRONG> <A HREF='MAGNET:?xt=urn:btih:{h1}&amp;dn=One'>720p</A></P>
            <P><STRONG>Episódio 02</STRONG> <a href=magnet:?xt=urn:btih:{h2}&#038;dn=Two>1080p</a></P>"#
        );
        let sections = parse_sections(&html);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].title, "DUBLADO");
        assert_eq!(sections[0].items.len(), 2);
        assert_eq!(sections[0].items[0].label, "Episódio 01");
        assert_eq!(
            sections[0].items[0].links[0].url,
            format!("magnet:?xt=urn:btih:{h1}&dn=One")
        );
        assert_eq!(
            sections[0].items[1].links[0].url,
            format!("magnet:?xt=urn:btih:{h2}&dn=Two")
        );
        let mags: Vec<String> = extract_magnets(&html)
            .into_iter()
            .map(|(_, u)| u)
            .collect();
        let sec_urls: Vec<String> = sections
            .iter()
            .flat_map(|s| s.items.iter())
            .flat_map(|it| it.links.iter())
            .map(|l| l.url.clone())
            .collect();
        assert_eq!(mags, sec_urls);
    }

    #[test]
    fn parse_post_movie_inline() {
        let h1 = hash('a');
        let h2 = hash('b');
        let content = format!(
            r#"
            <p><strong>Título Traduzido:</strong> Como Roubar um Banco</p>
            <p><strong>Título Original:</strong> Heist Movie</p>
            <p><strong>Lançamento:</strong> 2026</p>
            <p><strong>IMDb:</strong> 7,5/10</p>
            <p><a href="https://www.imdb.com/title/tt1234567/">IMDb</a></p>
            <p><strong>Qualidade:</strong> 1080p</p>
            <p><strong>Idioma:</strong> Português</p>
            <p><strong>Legenda:</strong> S/L</p>
            <p><strong>Sinopse:</strong> assaltantes planejam um golpe.</p>
            <p><strong>Download 1080p</strong> <a href="magnet:?xt=urn:btih:{h1}&amp;dn=Como">Download Magnet</a></p>
            <p><strong>Download 720p</strong> <a href="magnet:?xt=urn:btih:{h2}&#038;dn=Como720">Download Magnet</a></p>
            "#
        );
        let v: Value = serde_json::json!({
            "id": 42,
            "link": "https://comando1.com/como-roubar-um-banco/",
            "date": "2026-01-01T00:00:00",
            "title": { "rendered": "Como Roubar um Banco Torrent (2026) Dublado 1080p" },
            "content": { "rendered": content }
        });
        let m = parse_post(&v).expect("parse");
        assert_eq!(m.title, "Como Roubar um Banco");
        assert_eq!(m.year, Some(2026));
        assert_eq!(m.imdb, Some(7.5));
        assert_eq!(
            m.imdb_url.as_deref(),
            Some("https://www.imdb.com/title/tt1234567/")
        );
        assert_eq!(m.audio, AudioType::Dublado);
        assert!(!m.is_series);
        assert_eq!(m.magnets.len(), 2);
        assert_eq!(
            m.magnet.as_deref(),
            Some(format!("magnet:?xt=urn:btih:{h1}&dn=Como").as_str())
        );
        assert!(m.synopsis.as_deref().unwrap().contains("assaltantes"));
        assert_eq!(m.sections.len(), 1);
        assert_eq!(m.sections[0].items.len(), 2);
    }

    #[test]
    fn parse_post_series_dual_inline() {
        let h1 = hash('a');
        let content = format!(
            r#"
            <h2>DUBLADO</h2>
            <p><strong>8ª Temporada Completa</strong> <a href="magnet:?xt=urn:btih:{h1}&amp;dn=Chicago">WEB-DL</a></p>
            "#
        );
        let v: Value = serde_json::json!({
            "id": 43,
            "link": "https://comando1.com/series/chicago-pd-8-temporada-dual/",
            "date": "2026-01-01T00:00:00",
            "title": { "rendered": "Chicago P.D. – 8ª Temporada Torrent (2026) Dual" },
            "content": { "rendered": content }
        });
        let m = parse_post(&v).expect("parse");
        assert_eq!(m.audio, AudioType::Dual);
        assert!(m.is_series);
        assert_eq!(m.magnets.len(), 1);
        assert_eq!(
            m.magnets[0].magnet,
            format!("magnet:?xt=urn:btih:{h1}&dn=Chicago")
        );
        assert_eq!(m.sections.len(), 1);
        assert_eq!(m.sections[0].title, "DUBLADO");
        assert_eq!(m.sections[0].items[0].label, "8ª Temporada Completa");
        assert_eq!(m.sections[0].items[0].links[0].text, "WEB-DL");
    }

    #[test]
    fn poster_prefers_lazy_upload_and_skips_logo() {
        let html = r#"
            <img src="https://comando1.com/wp-content/uploads/logo-site.png" width="32" height="32">
            <img src="data:image/gif;base64,R0lGOD" data-src="https://comando1.com/wp-content/uploads/2020/05/Capa-250x370.jpg" width="250" height="370" alt="poster">
            <img src="https://image.tmdb.org/t/p/w342/abc.jpg" alt="poster">
        "#;
        let got = extract_poster_from_html(html).expect("poster");
        assert_eq!(
            got,
            "https://image.tmdb.org/t/p/w500/abc.jpg"
        );
        let only_lazy = r#"
            <img src="https://site.com/logo.png" width="40" height="40">
            <img data-lazy-src="https://site.com/wp-content/uploads/2017/03/salemS03-240x360.jpg" width="240" height="360">
        "#;
        assert_eq!(
            extract_poster_from_html(only_lazy).as_deref(),
            Some("https://site.com/wp-content/uploads/2017/03/salemS03.jpg")
        );
    }

    #[test]
    fn poster_picks_largest_srcset() {
        let html = r#"
            <img srcset="https://img.example/poster-200.jpg 200w, https://img.example/poster-800.jpg 800w" alt="capa">
        "#;
        let got = extract_poster_from_html(html).expect("poster");
        assert_eq!(got, "https://img.example/poster-800.jpg");
    }

    #[test]
    fn poster_uses_embedded_featured_media_first() {
        let v: Value = serde_json::json!({
            "id": 7,
            "link": "https://comando1.com/x/",
            "date": "2026-01-01T00:00:00",
            "title": { "rendered": "X Torrent" },
            "content": { "rendered": "<p>sem imagem</p>" },
            "_embedded": {
                "wp:featuredmedia": [{
                    "source_url": "https://image.tmdb.org/t/p/w342/feat.jpg"
                }]
            }
        });
        let m = parse_post(&v).expect("parse");
        assert_eq!(
            m.poster.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/feat.jpg")
        );
    }
}
