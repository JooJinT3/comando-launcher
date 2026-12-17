//! Normalização canônica de gêneros.
//!
//! O catálogo do site traz tags livres: sinônimos em inglês, erros de
//! digitação, gêneros compostos ("drama. romance", "comedia romantica",
//! "ficcao - suspense") e tags que não são gênero (demografias de anime,
//! temas, software etc.). Este módulo concentra a limpeza para que
//! buckets, filtros, badges e subgêneros usem exatamente as mesmas chaves.

/// Gêneros principais reconhecidos (mesmas chaves de `KNOWN_GENRES`).
pub const MAIN_GENRES: &[&str] = &[
    "acao",
    "aventura",
    "animacao",
    "anime",
    "biografia",
    "comedia",
    "crime",
    "documentario",
    "drama",
    "esporte",
    "familia",
    "fantasia",
    "ficcao",
    "ficcao cientifica",
    "faroeste",
    "guerra",
    "historia",
    "misterio",
    "musical",
    "romance",
    "suspense",
    "terror",
    "classico",
];

pub fn is_main_genre(key: &str) -> bool {
    MAIN_GENRES.contains(&key)
}

/// Dobra acentos, minúsculas e espaços (mesma forma de `app::norm`).
pub fn fold(s: &str) -> String {
    let s = s.replace("&nbsp;", " ").replace('\u{feff}', " ");
    let mut out = String::with_capacity(s.len());
    for ch in s.to_lowercase().chars() {
        let c = match ch {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            other => other,
        };
        if c.is_whitespace() {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Limpa uma tag de gênero para busca por palavras: só letras ASCII,
/// separadores viram espaço e ruído (dígitos, acentos soltos, colchetes)
/// é descartado. Ex.: "Drama. Romance" -> "drama romance";
/// "ficcao-cientifica" -> "ficcao cientifica"; "come´dia" -> "comedia".
pub fn clean_genre(raw: &str) -> String {
    let folded = fold(raw);
    let mut out = String::with_capacity(folded.len());
    for ch in folded.chars() {
        if ch.is_ascii_alphabetic() {
            out.push(ch);
        } else if matches!(
            ch,
            ' ' | '.' | ',' | ';' | ':' | '|' | '/' | '!' | '?' | '&' | '+' | '-' | '_'
                | '–' | '—' | '(' | ')' | '"' | '\''
        ) {
            out.push(' ');
        }
        // dígitos, "[", "]", "´", "ª", BOM residual etc. são ignorados
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_ficcao_token(t: &str) -> bool {
    matches!(t, "ficcao" | "ficao" | "ficccao")
        || (t.starts_with("fic")
            && t.len() >= 4
            && !matches!(t, "ficar" | "ficha" | "ficou" | "ficam"))
}

fn is_ciencia_token(t: &str) -> bool {
    t.starts_with("cient") || t.starts_with("ciet") || t.starts_with("cienc")
}

/// Sinônimos/erros de digitação de um único token.
pub fn single_alias(t: &str) -> Option<&'static str> {
    Some(match t {
        "acao" | "action" | "aca" | "luta" | "lutas" => "acao",
        "aventura" | "adventure" | "aventra" | "anvetura" | "aventua" | "avenura" => {
            "aventura"
        }
        "animacao" | "animation" | "animacoes" | "desenho" | "desenhos" | "animado" => {
            "animacao"
        }
        "anime" | "animes" => "anime",
        "biografia" | "biography" | "briografia" | "biogradia" | "biogrofia"
        | "bioografia" => "biografia",
        "comedia" | "comedy" | "comendia" | "comeda" => "comedia",
        "crime" | "criminal" | "policial" | "police" | "policia" => "crime",
        "documentario" | "documentary" | "docuementario" | "domcumentario"
        | "documental" => "documentario",
        "drama" | "dramas" | "dramatica" | "dramatico" => "drama",
        "esporte" | "esportes" | "sport" | "sports" | "corrida" | "futebol"
        | "basquete" => "esporte",
        "familia" | "family" | "infantil" | "kids" | "familiar" => "familia",
        "fantasia" | "fantasy" | "magia" => "fantasia",
        "ficcao" | "ficao" | "ficccao" | "fiction" => "ficcao",
        "faroeste" | "western" => "faroeste",
        "guerra" | "war" | "militar" => "guerra",
        "historia" | "history" | "historico" | "historias" => "historia",
        "misterio" | "mystery" => "misterio",
        "musical" | "musica" | "music" | "muical" | "musicais" => "musical",
        "romance" | "romantico" | "romantic" | "romantica" | "romace" | "romances" => {
            "romance"
        }
        "suspense" | "thriller" | "supense" | "suspens" | "suspence" | "suspente"
        | "susoense" | "vsuspense" | "suepense" => "suspense",
        "terror" | "horror" | "scary" | "terro" => "terror",
        "classico" | "classic" | "classica" | "classics" => "classico",
        _ => return None,
    })
}

const STOP_UNKNOWN: &[&str] = &["e", "and", "de", "da", "do", "em", "com", "the", "a", "o"];

/// Tenta reconhecer um gênero a partir da posição `i` dos tokens.
fn hit_at(toks: &[&str], i: usize) -> Option<(&'static str, usize)> {
    let t = toks[i];
    if let Some(n) = toks.get(i + 1).copied() {
        if is_ficcao_token(t) && is_ciencia_token(n) {
            return Some(("ficcao cientifica", 2));
        }
        if t == "science" && n == "fiction" {
            return Some(("ficcao cientifica", 2));
        }
        if t == "sci" && n == "fi" {
            return Some(("ficcao cientifica", 2));
        }
        if (t == "arte" || t == "artes") && n == "marciais" {
            return Some(("acao", 2));
        }
        if t == "desenho" && n == "animado" {
            return Some(("animacao", 2));
        }
    }
    single_alias(t).map(|k| (k, 1))
}

/// Classifica uma tag bruta em chaves canônicas (gêneros principais) +
/// tags temáticas desconhecidas preservadas (ex.: "shounen", "ecchi",
/// "sobrenatural", "super poderes"). Tags compostas geram todas as chaves.
pub fn classify_genre(raw: &str) -> Vec<String> {
    let cleaned = clean_genre(raw);
    if cleaned.is_empty() {
        return Vec::new();
    }
    let toks: Vec<&str> = cleaned.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    let mut unknown: Vec<&str> = Vec::new();

    let flush_unknown = |unknown: &mut Vec<&str>, out: &mut Vec<String>| {
        if unknown.is_empty() {
            return;
        }
        let phrase = unknown.join(" ");
        if !phrase.is_empty() && !out.contains(&phrase) {
            out.push(phrase);
        }
        unknown.clear();
    };

    let mut i = 0usize;
    while i < toks.len() {
        let t = toks[i];
        if let Some((key, used)) = hit_at(&toks, i) {
            flush_unknown(&mut unknown, &mut out);
            if !out.iter().any(|x| x == key) {
                out.push(key.to_string());
            }
            i += used;
        } else {
            if STOP_UNKNOWN.contains(&t) {
                // "contos de fada" preserva a frase; "comedia com acao"
                // descarta a preposição entre gêneros reconhecidos.
                let next_known = toks
                    .get(i + 1)
                    .map(|_| hit_at(&toks, i + 1).is_some())
                    .unwrap_or(false);
                if !unknown.is_empty() && !next_known {
                    unknown.push(t);
                }
            } else if t.len() > 1 {
                unknown.push(t);
            }
            i += 1;
        }
    }
    flush_unknown(&mut unknown, &mut out);
    out
}

/// Apenas os gêneros principais (canônicos) encontrados numa tag bruta.
pub fn canonical_genres(raw: &str) -> Vec<String> {
    classify_genre(raw)
        .into_iter()
        .filter(|k| is_main_genre(k))
        .collect()
}

fn canonical_key_of(raw: &str) -> String {
    let cleaned = clean_genre(raw);
    if cleaned.is_empty() {
        return String::new();
    }
    canonical_genres(raw)
        .into_iter()
        .next()
        .unwrap_or(cleaned)
}

/// Forma canônica de um gênero (primeira chave principal; fallback para
/// a tag limpa quando não é um gênero principal). Mantida para os pontos
/// que esperam uma única chave (filtros, cores, labels).
pub fn normalize_genre(s: &str) -> String {
    canonical_key_of(s)
}

/// Normaliza uma tag de gênero preservando temas desconhecidos — usado no
/// parsing de novos posts para gravar o catálogo já consistente.
pub fn normalize_genre_tags(raw: &str) -> Vec<String> {
    classify_genre(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typos_and_variants_map_to_main_genres() {
        assert_eq!(normalize_genre("terro"), "terror");
        assert_eq!(normalize_genre("comendia"), "comedia");
        assert_eq!(normalize_genre("supense"), "suspense");
        assert_eq!(normalize_genre("romace"), "romance");
        assert_eq!(normalize_genre("aca"), "acao");
        assert_eq!(normalize_genre("dramática"), "drama");
        assert_eq!(normalize_genre("esportes"), "esporte");
        assert_eq!(normalize_genre("animes"), "anime");
        assert_eq!(normalize_genre("desenho"), "animacao");
        assert_eq!(normalize_genre("ficcao-cientifica"), "ficcao cientifica");
        assert_eq!(normalize_genre("Ficção Científica"), "ficcao cientifica");
        assert_eq!(normalize_genre("come´dia"), "comedia");
        assert_eq!(normalize_genre("romance\u{feff}"), "romance");
    }

    #[test]
    fn compound_tags_are_split() {
        assert_eq!(canonical_genres("drama. romance"), vec!["drama", "romance"]);
        assert_eq!(canonical_genres("drama - ficcao - suspense"), vec!["drama", "ficcao", "suspense"]);
        assert_eq!(canonical_genres("comedia romantica"), vec!["comedia", "romance"]);
        assert_eq!(canonical_genres("comedia\u{a0}romantica"), vec!["comedia", "romance"]);
        assert_eq!(canonical_genres("comedia crime"), vec!["comedia", "crime"]);
        assert_eq!(canonical_genres("acao-aventura"), vec!["acao", "aventura"]);
        assert_eq!(canonical_genres("crime. ficcao-cientifica"), vec!["crime", "ficcao cientifica"]);
        assert_eq!(canonical_genres("ação e aventura"), vec!["acao", "aventura"]);
        assert_eq!(canonical_genres("Ação | Animação"), vec!["acao", "animacao"]);
        assert_eq!(canonical_genres("drama. comédia"), vec!["drama", "comedia"]);
    }

    #[test]
    fn theme_tags_are_preserved_but_not_main() {
        assert_eq!(classify_genre("shounen."), vec!["shounen"]);
        assert_eq!(classify_genre("super poderes"), vec!["super poderes"]);
        assert_eq!(classify_genre("musical (gospel)"), vec!["musical", "gospel"]);
        assert_eq!(classify_genre("animacao. drama"), vec!["animacao", "drama"]);
        assert_eq!(canonical_genres("vampiros"), Vec::<String>::new());
        assert_eq!(classify_genre("vampiros."), vec!["vampiros"]);
        assert!(classify_genre("-").is_empty());
        assert!(classify_genre("1.66").is_empty());
    }

    #[test]
    fn known_main_labels_resolve_to_known_keys() {
        let labels = [
            "Ação", "Aventura", "Animação", "Anime", "Biografia", "Comédia",
            "Crime", "Documentário", "Drama", "Esporte", "Família", "Fantasia",
            "Ficção", "Ficção Científica", "Faroeste", "Guerra", "História",
            "Mistério", "Musical", "Romance", "Suspense", "Terror", "Clássico",
        ];
        let mut keys = std::collections::HashSet::new();
        for label in labels {
            let key = normalize_genre(label);
            assert!(is_main_genre(&key), "label {label} -> {key}");
            assert!(keys.insert(key), "label duplicado: {label}");
        }
        assert_eq!(keys.len(), MAIN_GENRES.len());
        for key in MAIN_GENRES {
            assert!(keys.contains(*key), "chave sem label: {key}");
        }
        assert_eq!(normalize_genre("luta"), "acao");
        assert_eq!(normalize_genre("musical (gospel)"), "musical");
    }

    #[test]
    fn stop_words_do_not_break_unknown_phrases() {
        assert_eq!(classify_genre("Contos de fada"), vec!["contos de fada"]);
        assert_eq!(
            canonical_genres("musica e danca"),
            vec!["musical"]
        );
        assert_eq!(
            classify_genre("artes marciais super poderes"),
            vec!["acao", "super poderes"]
        );
    }
}
